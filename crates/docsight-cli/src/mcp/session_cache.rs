use docsight_core::{
    BlockContent, DocsightError, Document, DocumentFormat, DocumentSource, MemoryCoordinator,
    PressureLevel, PressureProbe, ResourceBudget,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct SessionCacheKey {
    pub canonical_path: PathBuf,
    pub file_size: u64,
    pub mtime_ns: u128,
    pub sha256: String,
    pub font_fingerprint: Option<String>,
}

impl SessionCacheKey {
    fn same_file(&self, other: &Self) -> bool {
        self.canonical_path == other.canonical_path
            && self.file_size == other.file_size
            && self.mtime_ns == other.mtime_ns
            && self.sha256 == other.sha256
    }
}

pub(super) struct CachedDocument {
    source: Arc<DocumentSource>,
    semantic_skip: Option<Arc<Document>>,
    semantic_hashed: Option<Arc<Document>>,
    laid_out: Option<Arc<Document>>,
    laid_out_docx: Option<Arc<docsight_layout::LaidOutDocument>>,
}

struct CacheSlot {
    key: SessionCacheKey,
    data: CachedDocument,
    estimated_bytes: usize,
    last_used: u64,
}

pub(crate) struct SessionCache {
    entries: BTreeMap<PathBuf, CacheSlot>,
    max_bytes: Option<usize>,
    used_bytes: usize,
    clock: u64,
    hits: u64,
    misses: u64,
    external_font_dir: bool,
    cached_font_fingerprint: Option<String>,
    budget: ResourceBudget,
    coordinator: MemoryCoordinator,
}

impl SessionCache {
    pub(crate) fn new(max_bytes: Option<usize>, external_font_dir: bool) -> Self {
        Self::with_pressure_probe(
            max_bytes,
            external_font_dir,
            Arc::new(docsight_worker::OsPressureProbe::new()),
        )
    }

    pub(crate) fn with_pressure_probe(
        max_bytes: Option<usize>,
        external_font_dir: bool,
        probe: Arc<dyn PressureProbe>,
    ) -> Self {
        Self {
            entries: BTreeMap::new(),
            max_bytes,
            used_bytes: 0,
            clock: 0,
            hits: 0,
            misses: 0,
            external_font_dir,
            cached_font_fingerprint: None,
            budget: ResourceBudget::default(),
            coordinator: MemoryCoordinator::with_refresh_interval(probe, Duration::ZERO),
        }
    }

    pub(crate) fn with_budget(mut self, budget: ResourceBudget) -> Self {
        self.budget = budget;
        self
    }

    pub(crate) fn set_budget(&mut self, budget: ResourceBudget) {
        if self.budget != budget {
            self.clear();
            self.budget = budget;
        }
    }

    pub(crate) fn evict_under_pressure(&mut self) -> usize {
        let level = self.coordinator.refresh_and_enforce();
        let (retain_fraction, min_keep) = match level {
            PressureLevel::Normal => return 0,
            PressureLevel::Moderate => (0.75, 1_usize),
            PressureLevel::Elevated => (0.40, 1_usize),
            PressureLevel::Critical => (0.0, 0_usize),
        };
        let target_bytes = ((self.used_bytes as f64) * retain_fraction).floor() as usize;
        let before = self.entries.len();
        self.evict_until_used_at_most_keeping(target_bytes, min_keep);
        for slot in self.entries.values() {
            if let Some(docx) = &slot.data.laid_out_docx {
                let _ = docx.fonts.trim_caches_to_fraction(retain_fraction);
            }
        }
        before.saturating_sub(self.entries.len())
    }

    #[cfg(test)]
    pub(crate) fn current_pressure_level(&self) -> PressureLevel {
        self.coordinator.current_level()
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.used_bytes = 0;
        self.clock = 0;
    }

    pub(super) fn stats(&self) -> (u64, u64, usize, usize) {
        (self.hits, self.misses, self.entries.len(), self.used_bytes)
    }

    fn font_fingerprint(&mut self) -> Result<String, DocsightError> {
        if !self.external_font_dir
            && let Some(cached) = &self.cached_font_fingerprint
        {
            return Ok(cached.clone());
        }
        let fingerprint = docsight_layout::font_fingerprint()?;
        if !self.external_font_dir {
            self.cached_font_fingerprint = Some(fingerprint.clone());
        }
        Ok(fingerprint)
    }

    fn touch_clock(&mut self) -> u64 {
        self.clock = self.clock.saturating_add(1);
        self.clock
    }

    pub(crate) fn open_source(
        &mut self,
        path: &Path,
        max_document_bytes: Option<u64>,
    ) -> Result<(SessionCacheKey, Arc<DocumentSource>), DocsightError> {
        self.open_source_inner(path, max_document_bytes, true)
    }

    pub(crate) fn open_source_semantic(
        &mut self,
        path: &Path,
        max_document_bytes: Option<u64>,
    ) -> Result<(SessionCacheKey, Arc<DocumentSource>), DocsightError> {
        self.open_source_inner(path, max_document_bytes, false)
    }

    fn open_source_inner(
        &mut self,
        path: &Path,
        max_document_bytes: Option<u64>,
        need_fonts: bool,
    ) -> Result<(SessionCacheKey, Arc<DocumentSource>), DocsightError> {
        let canonical_path = path.to_path_buf();
        let metadata = std::fs::metadata(&canonical_path).map_err(|source| DocsightError::Io {
            path: canonical_path.clone(),
            source,
        })?;
        let modified = metadata.modified().map_err(|source| DocsightError::Io {
            path: canonical_path.clone(),
            source,
        })?;
        let mtime_ns = modified
            .duration_since(UNIX_EPOCH)
            .map_err(|_| DocsightError::InvalidArgument {
                message: "document modification timestamp precedes Unix epoch".to_owned(),
            })?
            .as_nanos();
        let opened = DocumentSource::open_with_optional_limit(&canonical_path, max_document_bytes)?;
        let font_fingerprint = if need_fonts {
            Some(self.font_fingerprint()?)
        } else {
            None
        };
        let key = SessionCacheKey {
            canonical_path: canonical_path.clone(),
            file_size: metadata.len(),
            mtime_ns,
            sha256: opened.sha256().to_owned(),
            font_fingerprint,
        };
        if let Some(slot) = self.entries.get_mut(&canonical_path)
            && slot.key.same_file(&key)
        {
            let source = Arc::clone(&slot.data.source);
            let tick = self.touch_clock();
            if let Some(slot) = self.entries.get_mut(&canonical_path) {
                slot.last_used = tick;
            }
            return Ok((key, source));
        }
        Ok((key, Arc::new(opened)))
    }

    pub(crate) fn get_or_load_semantic(
        &mut self,
        key: &SessionCacheKey,
        source: &Arc<DocumentSource>,
    ) -> Result<Arc<Document>, DocsightError> {
        if let Some(slot) = self.entries.get(&key.canonical_path)
            && slot.key.same_file(key)
            && let Some(semantic) = slot.data.semantic_skip.as_ref()
        {
            let doc = Arc::clone(semantic);
            let tick = self.touch_clock();
            if let Some(slot) = self.entries.get_mut(&key.canonical_path) {
                slot.last_used = tick;
            }
            self.hits = self.hits.saturating_add(1);
            return Ok(doc);
        }
        self.misses = self.misses.saturating_add(1);
        let parsed = Arc::new(
            docsight_ingest::ingest_semantic_with_media_policy_and_budget(
                source,
                b"",
                docsight_ingest::MediaPolicy::Skip,
                &self.budget,
            )?,
        );
        self.upsert_slot(
            key.clone(),
            Arc::clone(source),
            Some(Arc::clone(&parsed)),
            None,
            None,
            None,
        );
        Ok(parsed)
    }

    pub(crate) fn get_or_load_document(
        &mut self,
        key: &SessionCacheKey,
        source: &Arc<DocumentSource>,
    ) -> Result<Arc<Document>, DocsightError> {
        if let Some(slot) = self.entries.get(&key.canonical_path)
            && slot.key == *key
            && let Some(laid_out) = &slot.data.laid_out
        {
            let doc = Arc::clone(laid_out);
            let tick = self.touch_clock();
            if let Some(slot) = self.entries.get_mut(&key.canonical_path) {
                slot.last_used = tick;
            }
            self.hits = self.hits.saturating_add(1);
            return Ok(doc);
        }
        self.misses = self.misses.saturating_add(1);
        match source.format() {
            DocumentFormat::Docx => {
                let semantic = self
                    .existing_semantic_hashed(key)
                    .map(|doc| Ok((*doc).clone()))
                    .unwrap_or_else(|| {
                        docsight_ingest::ingest_semantic_with_media_policy_and_budget(
                            source,
                            b"",
                            docsight_ingest::MediaPolicy::HashAndLoad,
                            &self.budget,
                        )
                    })?;
                let laid_out_docx = Arc::new(docsight_layout::layout_docx_with_budget(
                    semantic,
                    &self.budget,
                )?);
                let doc = Arc::clone(&laid_out_docx.document);
                self.upsert_slot(
                    key.clone(),
                    Arc::clone(source),
                    None,
                    None,
                    Some(Arc::clone(&doc)),
                    Some(laid_out_docx),
                );
                Ok(doc)
            }
            DocumentFormat::Pdf => {
                let doc = Arc::new(
                    docsight_pdf::PdfDocument::open_with_password_and_budget(
                        source,
                        b"",
                        &self.budget,
                    )?
                    .to_document()?,
                );
                self.upsert_slot(
                    key.clone(),
                    Arc::clone(source),
                    None,
                    None,
                    Some(Arc::clone(&doc)),
                    None,
                );
                Ok(doc)
            }
        }
    }

    pub(crate) fn get_or_load_docx_layout(
        &mut self,
        key: &SessionCacheKey,
        source: &Arc<DocumentSource>,
    ) -> Result<Arc<docsight_layout::LaidOutDocument>, DocsightError> {
        if let Some(slot) = self.entries.get(&key.canonical_path)
            && slot.key == *key
            && let Some(laid_out_docx) = &slot.data.laid_out_docx
        {
            let layout = Arc::clone(laid_out_docx);
            let tick = self.touch_clock();
            if let Some(slot) = self.entries.get_mut(&key.canonical_path) {
                slot.last_used = tick;
            }
            self.hits = self.hits.saturating_add(1);
            return Ok(layout);
        }
        self.misses = self.misses.saturating_add(1);
        let semantic = self
            .existing_semantic_hashed(key)
            .map(|doc| Ok((*doc).clone()))
            .unwrap_or_else(|| {
                docsight_ingest::ingest_semantic_with_media_policy_and_budget(
                    source,
                    b"",
                    docsight_ingest::MediaPolicy::HashAndLoad,
                    &self.budget,
                )
            })?;
        let laid_out_docx = Arc::new(docsight_layout::layout_docx_with_budget(
            semantic,
            &self.budget,
        )?);
        let doc = Arc::clone(&laid_out_docx.document);
        self.upsert_slot(
            key.clone(),
            Arc::clone(source),
            None,
            None,
            Some(doc),
            Some(Arc::clone(&laid_out_docx)),
        );
        Ok(laid_out_docx)
    }

    fn existing_semantic_hashed(&self, key: &SessionCacheKey) -> Option<Arc<Document>> {
        self.entries
            .get(&key.canonical_path)
            .filter(|slot| slot.key.same_file(key))
            .and_then(|slot| slot.data.semantic_hashed.as_ref().map(Arc::clone))
    }

    fn upsert_slot(
        &mut self,
        key: SessionCacheKey,
        source: Arc<DocumentSource>,
        semantic_skip: Option<Arc<Document>>,
        semantic_hashed: Option<Arc<Document>>,
        laid_out: Option<Arc<Document>>,
        laid_out_docx: Option<Arc<docsight_layout::LaidOutDocument>>,
    ) {
        let mut final_key = key.clone();
        let mut merged_semantic_skip = semantic_skip;
        let mut merged_semantic_hashed = semantic_hashed;
        let mut merged_laid_out = laid_out;
        let mut merged_laid_out_docx = laid_out_docx;
        if let Some(existing) = self.entries.remove(&key.canonical_path) {
            self.used_bytes = self.used_bytes.saturating_sub(existing.estimated_bytes);
            if existing.key.same_file(&key) {
                if merged_semantic_skip.is_none() {
                    merged_semantic_skip = existing.data.semantic_skip;
                }
                if merged_semantic_hashed.is_none() {
                    merged_semantic_hashed = existing.data.semantic_hashed;
                }
                if existing.key == key || key.font_fingerprint.is_none() {
                    if merged_laid_out.is_none() {
                        merged_laid_out = existing.data.laid_out;
                    }
                    if merged_laid_out_docx.is_none() {
                        merged_laid_out_docx = existing.data.laid_out_docx;
                    }
                    if key.font_fingerprint.is_none() && existing.key.font_fingerprint.is_some() {
                        final_key = existing.key;
                    }
                }
            }
        }
        if merged_laid_out_docx.is_some() {
            merged_semantic_skip = None;
            merged_semantic_hashed = None;
        }
        let estimated_bytes = estimate_slot_bytes(
            &source,
            merged_semantic_skip.as_deref(),
            merged_semantic_hashed.as_deref(),
            merged_laid_out.as_ref(),
            merged_laid_out_docx.as_deref(),
        );
        if let Some(max_bytes) = self.max_bytes {
            if estimated_bytes > max_bytes {
                return;
            }
            self.evict_until_fits(estimated_bytes, max_bytes);
        }
        let tick = self.touch_clock();
        self.used_bytes = self.used_bytes.saturating_add(estimated_bytes);
        self.entries.insert(
            final_key.canonical_path.clone(),
            CacheSlot {
                key: final_key,
                data: CachedDocument {
                    source,
                    semantic_skip: merged_semantic_skip,
                    semantic_hashed: merged_semantic_hashed,
                    laid_out: merged_laid_out,
                    laid_out_docx: merged_laid_out_docx,
                },
                estimated_bytes,
                last_used: tick,
            },
        );
    }

    fn evict_until_fits(&mut self, incoming: usize, max_bytes: usize) {
        self.evict_until_used_at_most_keeping(max_bytes.saturating_sub(incoming), 0);
    }

    fn evict_until_used_at_most_keeping(&mut self, target_bytes: usize, min_keep: usize) {
        while self.used_bytes > target_bytes && self.entries.len() > min_keep {
            let victim = self
                .entries
                .iter()
                .min_by_key(|(path, slot)| (slot.last_used, *path))
                .map(|(path, _)| path.clone());
            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.used_bytes = self.used_bytes.saturating_sub(removed.estimated_bytes);
            }
        }
    }
}

fn estimate_slot_bytes(
    source: &DocumentSource,
    semantic_skip: Option<&Document>,
    semantic_hashed: Option<&Document>,
    laid_out: Option<&Arc<Document>>,
    laid_out_docx: Option<&docsight_layout::LaidOutDocument>,
) -> usize {
    let mut total = if source.source().as_slice().is_some() {
        usize::try_from(source.size_bytes()).unwrap_or(usize::MAX)
    } else {
        256
    };
    if let Some(doc) = semantic_skip {
        total = total.saturating_add(estimate_document_bytes(doc));
    }
    if let Some(doc) = semantic_hashed {
        total = total.saturating_add(estimate_document_bytes(doc));
    }
    if let Some(doc) = laid_out {
        let shared_with_docx = laid_out_docx.is_some_and(|docx| Arc::ptr_eq(&docx.document, doc));
        if !shared_with_docx {
            total = total.saturating_add(estimate_document_bytes(doc));
        }
    }
    if let Some(docx) = laid_out_docx {
        total = total.saturating_add(estimate_document_bytes(&docx.document));
        total = total.saturating_add(docx.fonts.cached_bytes());
        for page in &docx.pages {
            total = total.saturating_add(
                page.runs
                    .iter()
                    .map(|run| {
                        run.text
                            .len()
                            .saturating_add(run.font_family.len())
                            .saturating_add(64)
                    })
                    .fold(0_usize, usize::saturating_add),
            );
            total = total.saturating_add(page.borders.len().saturating_mul(32));
            total = total.saturating_add(page.fills.len().saturating_mul(32));
            total = total.saturating_add(page.images.len().saturating_mul(96));
        }
    }
    total
}

fn opt_str_bytes(value: &Option<String>) -> usize {
    value.as_ref().map_or(0, String::len)
}

fn estimate_outline_bytes(items: &[docsight_core::OutlineItem]) -> usize {
    let mut total = 0_usize;
    let mut stack = vec![items];
    while let Some(slice) = stack.pop() {
        for item in slice {
            total = total
                .saturating_add(64)
                .saturating_add(item.title.len())
                .saturating_add(opt_str_bytes(&item.destination));
            if !item.children.is_empty() {
                stack.push(&item.children);
            }
        }
    }
    total
}

fn estimate_structure_bytes(nodes: &[docsight_core::StructureNode]) -> usize {
    let mut total = 0_usize;
    let mut stack = vec![nodes];
    while let Some(slice) = stack.pop() {
        for node in slice {
            total = total
                .saturating_add(64)
                .saturating_add(node.role.len())
                .saturating_add(opt_str_bytes(&node.alt_text))
                .saturating_add(opt_str_bytes(&node.actual_text))
                .saturating_add(opt_str_bytes(&node.lang))
                .saturating_add(node.mcids.len().saturating_mul(8));
            if !node.children.is_empty() {
                stack.push(&node.children);
            }
        }
    }
    total
}

fn estimate_block_bytes(block: &docsight_core::Block) -> usize {
    let mut total = 128_usize
        .saturating_add(block.id.as_str().len())
        .saturating_add(block.source.path.len())
        .saturating_add(block.continuations.len().saturating_mul(32));
    for run in &block.inline_runs {
        total = total
            .saturating_add(64)
            .saturating_add(run.text.len())
            .saturating_add(run.source.path.len())
            .saturating_add(opt_str_bytes(&run.format.font_family));
    }
    total = total.saturating_add(match &block.content {
        BlockContent::Paragraph(paragraph) => paragraph
            .text
            .len()
            .saturating_add(opt_str_bytes(&paragraph.style_id))
            .saturating_add(64),
        BlockContent::Heading(heading) => heading
            .text
            .len()
            .saturating_add(opt_str_bytes(&heading.style_id))
            .saturating_add(64),
        BlockContent::ListItem(item) => item
            .text
            .len()
            .saturating_add(opt_str_bytes(&item.numbering_id))
            .saturating_add(64),
        BlockContent::Table(table) => table
            .cells
            .iter()
            .map(|cell| {
                cell.blocks
                    .iter()
                    .map(estimate_block_bytes)
                    .fold(0_usize, usize::saturating_add)
                    .saturating_add(cell.text.len())
                    .saturating_add(cell.continuations.len().saturating_mul(32))
                    .saturating_add(64)
            })
            .fold(0_usize, usize::saturating_add),
        BlockContent::Figure(figure) => opt_str_bytes(&figure.caption)
            .saturating_add(opt_str_bytes(&figure.alt_text))
            .saturating_add(opt_str_bytes(&figure.resource_id))
            .saturating_add(64),
        BlockContent::Shape(shape) => opt_str_bytes(&shape.label).saturating_add(64),
        BlockContent::Note(note) => note.text.len().saturating_add(64),
        BlockContent::Unknown(unknown) => opt_str_bytes(&unknown.details).saturating_add(128),
    });
    total
}

fn estimate_document_bytes(doc: &Document) -> usize {
    let mut total = 256_usize
        .saturating_add(doc.id.len())
        .saturating_add(doc.sha256.len())
        .saturating_add(opt_str_bytes(&doc.metadata.title))
        .saturating_add(opt_str_bytes(&doc.metadata.author))
        .saturating_add(opt_str_bytes(&doc.metadata.subject))
        .saturating_add(opt_str_bytes(&doc.metadata.producer));
    for (k, v) in &doc.metadata.custom_properties {
        total = total
            .saturating_add(k.len())
            .saturating_add(v.len())
            .saturating_add(32);
    }
    for style in &doc.styles {
        total = total
            .saturating_add(128)
            .saturating_add(style.id.as_str().len())
            .saturating_add(style.name.as_ref().map_or(0, |s| s.as_str().len()))
            .saturating_add(opt_str_bytes(&style.based_on));
    }
    total = total.saturating_add(doc.sections.len().saturating_mul(128));
    for resource in &doc.resources {
        total = total
            .saturating_add(128)
            .saturating_add(resource.id.as_str().len())
            .saturating_add(resource.name.len())
            .saturating_add(opt_str_bytes(&resource.mime_type))
            .saturating_add(opt_str_bytes(&resource.content_sha256));
    }
    for link in &doc.links {
        total = total
            .saturating_add(128)
            .saturating_add(link.text.as_str().len())
            .saturating_add(link.target.as_str().len())
            .saturating_add(opt_str_bytes(&link.anchor_path));
    }
    for comment in &doc.comments {
        total = total
            .saturating_add(128)
            .saturating_add(comment.id.as_str().len())
            .saturating_add(comment.text.as_str().len())
            .saturating_add(opt_str_bytes(&comment.author));
    }
    for record in &doc.tracked_changes.records {
        total = total
            .saturating_add(96)
            .saturating_add(record.id.as_str().len())
            .saturating_add(record.text.as_str().len())
            .saturating_add(opt_str_bytes(&record.author))
            .saturating_add(opt_str_bytes(&record.date));
    }
    total = total.saturating_add(
        doc.warnings
            .iter()
            .map(|warning| {
                warning
                    .code
                    .len()
                    .saturating_add(warning.message.len())
                    .saturating_add(warning.effect.len())
                    .saturating_add(64)
            })
            .fold(0_usize, usize::saturating_add),
    );
    total = total.saturating_add(estimate_outline_bytes(&doc.outlines));
    for label in &doc.page_labels {
        total = total.saturating_add(32).saturating_add(label.label.len());
    }
    total = total.saturating_add(estimate_structure_bytes(&doc.structure_tree));
    for field in &doc.form_fields {
        total = total
            .saturating_add(64)
            .saturating_add(field.name.len())
            .saturating_add(opt_str_bytes(&field.value))
            .saturating_add(opt_str_bytes(&field.default_value));
    }
    if let Some(xmp) = &doc.xmp_metadata {
        total = total
            .saturating_add(64)
            .saturating_add(opt_str_bytes(&xmp.title))
            .saturating_add(opt_str_bytes(&xmp.description))
            .saturating_add(opt_str_bytes(&xmp.creator_tool))
            .saturating_add(opt_str_bytes(&xmp.producer))
            .saturating_add(opt_str_bytes(&xmp.create_date))
            .saturating_add(opt_str_bytes(&xmp.modify_date))
            .saturating_add(
                xmp.creators
                    .iter()
                    .map(String::len)
                    .fold(0_usize, usize::saturating_add),
            )
            .saturating_add(
                xmp.subjects
                    .iter()
                    .map(String::len)
                    .fold(0_usize, usize::saturating_add),
            );
    }
    for attachment in &doc.attachments {
        total = total
            .saturating_add(64)
            .saturating_add(attachment.name.len())
            .saturating_add(opt_str_bytes(&attachment.description))
            .saturating_add(opt_str_bytes(&attachment.mime_type))
            .saturating_add(attachment.sha256.len());
    }
    for bookmark in &doc.bookmarks {
        total = total
            .saturating_add(64)
            .saturating_add(bookmark.id.len())
            .saturating_add(bookmark.name.len());
    }
    for font in &doc.font_table {
        total = total
            .saturating_add(64)
            .saturating_add(font.name.len())
            .saturating_add(opt_str_bytes(&font.alt_name))
            .saturating_add(opt_str_bytes(&font.panose1));
    }
    for part in &doc.custom_xml_parts {
        total = total
            .saturating_add(64)
            .saturating_add(part.path.len())
            .saturating_add(part.sha256.len());
    }
    for page in &doc.pages {
        total = total.saturating_add(128);
        total = total.saturating_add(page.block_ids.len().saturating_mul(64));
        total = total.saturating_add(page.continued_block_ids.len().saturating_mul(64));
        for overlay in &page.overlays {
            total = total
                .saturating_add(96)
                .saturating_add(overlay.text.len())
                .saturating_add(overlay.source.path.len())
                .saturating_add(opt_str_bytes(&overlay.subtype))
                .saturating_add(opt_str_bytes(&overlay.author))
                .saturating_add(opt_str_bytes(&overlay.subject));
        }
    }
    for block in &doc.blocks {
        total = total.saturating_add(estimate_block_bytes(block));
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_docx_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/validation/sample_features.docx")
    }

    #[test]
    fn session_cache_reuses_and_invalidates_on_file_and_font_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let doc_path = dir.path().join("doc.docx");
        std::fs::copy(sample_docx_path(), &doc_path)?;

        let mut cache = SessionCache::new(Some(64 * 1024 * 1024), false);
        let (key1, src1) = cache.open_source(&doc_path, Some(64 * 1024 * 1024))?;
        assert!(src1.source().as_slice().is_none());
        let doc1 = cache.get_or_load_document(&key1, &src1)?;
        assert_eq!(cache.stats().0, 0);
        assert_eq!(cache.stats().1, 1);

        let (key2, src2) = cache.open_source(&doc_path, Some(64 * 1024 * 1024))?;
        assert_eq!(key1, key2);
        let doc2 = cache.get_or_load_document(&key2, &src2)?;
        assert!(Arc::ptr_eq(&doc1, &doc2));
        assert_eq!(cache.stats().0, 1);
        assert_eq!(cache.stats().1, 1);

        let layout = cache.get_or_load_docx_layout(&key2, &src2)?;
        assert_eq!(layout.document.sha256, doc1.sha256);
        assert_eq!(cache.stats().0, 2);

        let mut changed_font_key = key2.clone();
        changed_font_key.font_fingerprint = Some("0".repeat(64));
        let doc_font = cache.get_or_load_document(&changed_font_key, &src2)?;
        assert!(!Arc::ptr_eq(&doc1, &doc_font));
        assert_eq!(cache.stats().1, 2);

        let first_pdf = build_simple_pdf("First");
        let pdf_path = dir.path().join("mutable.pdf");
        std::fs::write(&pdf_path, &first_pdf)?;
        let (pkey1, psrc1) = cache.open_source(&pdf_path, Some(64 * 1024 * 1024))?;
        let pdoc1 = cache.get_or_load_document(&pkey1, &psrc1)?;
        assert!(pdoc1.blocks[0].text().contains("First"));

        let second_pdf = build_simple_pdf("After");
        assert_eq!(first_pdf.len(), second_pdf.len());
        std::fs::write(&pdf_path, &second_pdf)?;
        let (pkey2, psrc2) = cache.open_source(&pdf_path, Some(64 * 1024 * 1024))?;
        assert_ne!(pkey1.sha256, pkey2.sha256);
        let pdoc2 = cache.get_or_load_document(&pkey2, &psrc2)?;
        assert!(pdoc2.blocks[0].text().contains("After"));
        Ok(())
    }

    fn build_simple_pdf(text: &str) -> Vec<u8> {
        let stream = format!("BT /F1 12 Tf 10 50 Td ({text}) Tj ET");
        let objects = [
            "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_owned(),
            "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_owned(),
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n".to_owned(),
            format!(
                "4 0 obj\n<< /Length {} >>\nstream\n{stream}\nendstream\nendobj\n",
                stream.len()
            ),
            "5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_owned(),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::with_capacity(objects.len());
        for obj in &objects {
            offsets.push(out.len());
            out.extend_from_slice(obj.as_bytes());
        }
        let xref_offset = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for offset in offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    #[test]
    fn session_cache_evicts_lru_deterministically() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("a.docx");
        let b = dir.path().join("b.docx");
        std::fs::copy(sample_docx_path(), &a)?;
        std::fs::copy(sample_docx_path(), &b)?;

        let mut probe = SessionCache::new(Some(64 * 1024 * 1024), false);
        let (ka, sa) = probe.open_source(&a, Some(64 * 1024 * 1024))?;
        let _ = probe.get_or_load_document(&ka, &sa)?;
        let one_entry_bytes = probe.stats().3;

        let mut bounded = SessionCache::new(Some(one_entry_bytes), false);
        let (ka, sa) = bounded.open_source(&a, Some(64 * 1024 * 1024))?;
        let _ = bounded.get_or_load_document(&ka, &sa)?;
        assert_eq!(bounded.stats().2, 1);

        let (kb, sb) = bounded.open_source(&b, Some(64 * 1024 * 1024))?;
        let _ = bounded.get_or_load_document(&kb, &sb)?;
        assert_eq!(bounded.stats().2, 1);
        assert!(bounded.entries.contains_key(&kb.canonical_path));
        assert!(!bounded.entries.contains_key(&ka.canonical_path));

        let mut tiny = SessionCache::new(Some(1), false);
        let (ka, sa) = tiny.open_source(&a, Some(64 * 1024 * 1024))?;
        let _ = tiny.get_or_load_document(&ka, &sa)?;
        assert_eq!(tiny.stats().2, 0);
        Ok(())
    }

    #[test]
    fn session_cache_evicts_deterministically_under_os_pressure()
    -> Result<(), Box<dyn std::error::Error>> {
        use docsight_core::{DiskSpaceSnapshot, SystemMemorySnapshot};
        use std::sync::Mutex;

        struct MockProbe(Mutex<SystemMemorySnapshot>);
        impl PressureProbe for MockProbe {
            fn memory_snapshot(&self) -> Option<SystemMemorySnapshot> {
                self.0.lock().ok().map(|guard| *guard)
            }
            fn disk_snapshot(&self, _path: &Path) -> Option<DiskSpaceSnapshot> {
                None
            }
        }

        let probe = Arc::new(MockProbe(Mutex::new(SystemMemorySnapshot {
            total_bytes: 1000,
            available_bytes: 800,
            process_rss_bytes: Some(100),
            cgroup_limit_bytes: None,
            cgroup_current_bytes: None,
            psi_some_avg10_millipct: None,
        })));
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("a.docx");
        let b = dir.path().join("b.docx");
        let c = dir.path().join("c.docx");
        let d = dir.path().join("d.docx");
        for path in [&a, &b, &c, &d] {
            std::fs::copy(sample_docx_path(), path)?;
        }

        let mut cache = SessionCache::with_pressure_probe(
            None,
            false,
            Arc::clone(&probe) as Arc<dyn PressureProbe>,
        );
        for path in [&a, &b, &c, &d] {
            let (key, source) = cache.open_source(path, None)?;
            let _ = cache.get_or_load_document(&key, &source)?;
        }
        assert_eq!(cache.stats().2, 4);

        probe.0.lock().map_err(|_| "lock poisoned")?.available_bytes = 200;
        assert!(cache.evict_under_pressure() >= 1);
        assert_eq!(cache.current_pressure_level(), PressureLevel::Moderate);
        assert!(!cache.entries.contains_key(&a));

        probe.0.lock().map_err(|_| "lock poisoned")?.available_bytes = 20;
        assert!(cache.evict_under_pressure() >= 1);
        assert_eq!(cache.current_pressure_level(), PressureLevel::Critical);
        assert_eq!(cache.stats().2, 0);
        Ok(())
    }
}
