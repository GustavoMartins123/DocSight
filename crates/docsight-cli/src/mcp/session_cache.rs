use docsight_core::{
    BlockContent, DocsightError, Document, DocumentFormat, DocumentSource, ResourceBudget,
};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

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
    max_bytes: usize,
    used_bytes: usize,
    clock: u64,
    hits: u64,
    misses: u64,
    external_font_dir: bool,
    cached_font_fingerprint: Option<String>,
    budget: ResourceBudget,
}

impl SessionCache {
    pub(crate) fn new(max_bytes: usize, external_font_dir: bool) -> Self {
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
        max_document_bytes: u64,
    ) -> Result<(SessionCacheKey, Arc<DocumentSource>), DocsightError> {
        self.open_source_inner(path, max_document_bytes, true)
    }

    pub(crate) fn open_source_semantic(
        &mut self,
        path: &Path,
        max_document_bytes: u64,
    ) -> Result<(SessionCacheKey, Arc<DocumentSource>), DocsightError> {
        self.open_source_inner(path, max_document_bytes, false)
    }

    fn open_source_inner(
        &mut self,
        path: &Path,
        max_document_bytes: u64,
        need_fonts: bool,
    ) -> Result<(SessionCacheKey, Arc<DocumentSource>), DocsightError> {
        let canonical_path = path.to_path_buf();
        let file = std::fs::File::open(&canonical_path).map_err(|source| DocsightError::Io {
            path: canonical_path.clone(),
            source,
        })?;
        let metadata = file.metadata().map_err(|source| DocsightError::Io {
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
        let mut bytes = Vec::new();
        file.take(max_document_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|source| DocsightError::Io {
                path: canonical_path.clone(),
                source,
            })?;
        if bytes.len() as u64 > max_document_bytes {
            return Err(DocsightError::ResourceLimit {
                resource: "document bytes".to_owned(),
                limit: max_document_bytes,
            });
        }
        let opened = DocumentSource::from_bytes(bytes)?;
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
            && let Some(semantic) = slot
                .data
                .semantic_skip
                .as_ref()
                .or(slot.data.semantic_hashed.as_ref())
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
                let semantic_arc = self
                    .existing_semantic_hashed(key)
                    .unwrap_or_else(|| Arc::new(semantic.clone()));
                let laid_out_docx = Arc::new(docsight_layout::layout_docx_with_budget(
                    semantic,
                    &self.budget,
                )?);
                let doc = Arc::new(laid_out_docx.document.clone());
                self.upsert_slot(
                    key.clone(),
                    Arc::clone(source),
                    None,
                    Some(semantic_arc),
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
        let semantic_arc = self
            .existing_semantic_hashed(key)
            .unwrap_or_else(|| Arc::new(semantic.clone()));
        let laid_out_docx = Arc::new(docsight_layout::layout_docx_with_budget(
            semantic,
            &self.budget,
        )?);
        let doc = Arc::new(laid_out_docx.document.clone());
        self.upsert_slot(
            key.clone(),
            Arc::clone(source),
            None,
            Some(semantic_arc),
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
        let estimated_bytes = estimate_slot_bytes(
            &source,
            merged_semantic_skip.as_deref(),
            merged_semantic_hashed.as_deref(),
            merged_laid_out.as_deref(),
            merged_laid_out_docx.as_deref(),
        );
        if estimated_bytes > self.max_bytes {
            return;
        }
        self.evict_until_fits(estimated_bytes);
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

    fn evict_until_fits(&mut self, incoming: usize) {
        while self.used_bytes.saturating_add(incoming) > self.max_bytes {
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
    laid_out: Option<&Document>,
    laid_out_docx: Option<&docsight_layout::LaidOutDocument>,
) -> usize {
    let mut total = source.bytes().len();
    if let Some(doc) = semantic_skip {
        total = total.saturating_add(estimate_document_bytes(doc));
    }
    if let Some(doc) = semantic_hashed {
        total = total.saturating_add(estimate_document_bytes(doc));
    }
    if let Some(doc) = laid_out {
        total = total.saturating_add(estimate_document_bytes(doc));
    }
    if let Some(docx) = laid_out_docx {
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

fn estimate_document_bytes(doc: &Document) -> usize {
    let mut total = 256_usize
        .saturating_add(doc.id.len())
        .saturating_add(doc.sha256.len());
    total = total.saturating_add(doc.styles.len().saturating_mul(128));
    total = total.saturating_add(doc.sections.len().saturating_mul(128));
    total = total.saturating_add(doc.resources.len().saturating_mul(128));
    total = total.saturating_add(doc.links.len().saturating_mul(128));
    total = total.saturating_add(doc.comments.len().saturating_mul(128));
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
    for page in &doc.pages {
        total = total.saturating_add(128);
        total = total.saturating_add(page.block_ids.len().saturating_mul(64));
        total = total.saturating_add(page.continued_block_ids.len().saturating_mul(64));
        total = total.saturating_add(page.overlays.len().saturating_mul(96));
    }
    for block in &doc.blocks {
        total = total.saturating_add(128);
        total = total.saturating_add(block.id.as_str().len());
        total = total.saturating_add(block.source.path.len());
        total = total.saturating_add(match &block.content {
            BlockContent::Paragraph(paragraph) => paragraph.text.len().saturating_add(64),
            BlockContent::Heading(heading) => heading.text.len().saturating_add(64),
            BlockContent::ListItem(item) => item.text.len().saturating_add(64),
            BlockContent::Table(table) => table
                .cells
                .iter()
                .map(|cell| {
                    cell.blocks
                        .len()
                        .saturating_mul(128)
                        .saturating_add(cell.text.len())
                })
                .fold(0_usize, usize::saturating_add),
            BlockContent::Figure(figure) => figure
                .caption
                .as_ref()
                .map_or(0, String::len)
                .saturating_add(figure.alt_text.as_ref().map_or(0, String::len))
                .saturating_add(64),
            BlockContent::Shape(shape) => shape
                .label
                .as_ref()
                .map_or(0, String::len)
                .saturating_add(64),
            BlockContent::Note(note) => note.text.len().saturating_add(64),
            BlockContent::Unknown(unknown) => unknown
                .details
                .as_ref()
                .map_or(0, String::len)
                .saturating_add(128),
        });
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

        let mut cache = SessionCache::new(64 * 1024 * 1024, false);
        let (key1, src1) = cache.open_source(&doc_path, 64 * 1024 * 1024)?;
        let doc1 = cache.get_or_load_document(&key1, &src1)?;
        assert_eq!(cache.stats().0, 0);
        assert_eq!(cache.stats().1, 1);

        let (key2, src2) = cache.open_source(&doc_path, 64 * 1024 * 1024)?;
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
        let (pkey1, psrc1) = cache.open_source(&pdf_path, 64 * 1024 * 1024)?;
        let pdoc1 = cache.get_or_load_document(&pkey1, &psrc1)?;
        assert!(pdoc1.blocks[0].text().contains("First"));

        let second_pdf = build_simple_pdf("After");
        assert_eq!(first_pdf.len(), second_pdf.len());
        std::fs::write(&pdf_path, &second_pdf)?;
        let (pkey2, psrc2) = cache.open_source(&pdf_path, 64 * 1024 * 1024)?;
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

        let mut probe = SessionCache::new(64 * 1024 * 1024, false);
        let (ka, sa) = probe.open_source(&a, 64 * 1024 * 1024)?;
        let _ = probe.get_or_load_document(&ka, &sa)?;
        let one_entry_bytes = probe.stats().3;

        let mut bounded = SessionCache::new(one_entry_bytes, false);
        let (ka, sa) = bounded.open_source(&a, 64 * 1024 * 1024)?;
        let _ = bounded.get_or_load_document(&ka, &sa)?;
        assert_eq!(bounded.stats().2, 1);

        let (kb, sb) = bounded.open_source(&b, 64 * 1024 * 1024)?;
        let _ = bounded.get_or_load_document(&kb, &sb)?;
        assert_eq!(bounded.stats().2, 1);
        assert!(bounded.entries.contains_key(&kb.canonical_path));
        assert!(!bounded.entries.contains_key(&ka.canonical_path));

        let mut tiny = SessionCache::new(1, false);
        let (ka, sa) = tiny.open_source(&a, 64 * 1024 * 1024)?;
        let _ = tiny.get_or_load_document(&ka, &sa)?;
        assert_eq!(tiny.stats().2, 0);
        Ok(())
    }
}
