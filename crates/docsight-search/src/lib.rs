mod find;

pub use find::{
    FindMatch, FindMode, FindObjectKind, FindRequest, FindResult, FindSummary, MAX_FIND_MATCHES,
    MAX_FIND_REGEX_NEST_LIMIT, find, find_streaming, find_streaming_with_limit, find_summary,
    find_summary_with_index, find_summary_with_index_with_limit, find_summary_with_limit,
    find_summary_with_reader, find_summary_with_reader_with_limit, find_with_index,
    find_with_index_and_limit, find_with_index_streaming, find_with_index_streaming_with_limit,
    find_with_limit, find_with_reader, find_with_reader_and_limit, find_with_reader_streaming,
    find_with_reader_streaming_with_limit,
};

use crate::find::MAX_FIND_REGEX_BYTES;
use docsight_core::{
    Block, BlockContent, BlockContinuation, BlockKind, Diagnostic, DocsightError, Document,
    DocumentFormat, DocumentObject, FxHashMap, Hyperlink, ObjectId, Overlay, OverlayKind, Rect,
    SpatialEntry, SpatialSidecarIndex, SpatialSidecarReader, StructureNode, TableCell,
};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

const RESOLVE_MATCHING: &str = "normalized_lexical";
const RESOLVE_THRESHOLD: f64 = 0.35;
const RESOLVE_AMBIGUITY_MARGIN: f64 = 0.03;
const MAX_DQL_DEPTH: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticKind {
    Paragraph,
    Heading,
    ListItem,
    Table,
    Figure,
    Shape,
    Note,
    Unknown,
    Header,
    Footer,
    Watermark,
    CommentMarker,
    Annotation,
    TableCell,
    Hyperlink,
}

impl From<BlockKind> for SemanticKind {
    fn from(kind: BlockKind) -> Self {
        match kind {
            BlockKind::Paragraph => Self::Paragraph,
            BlockKind::Heading => Self::Heading,
            BlockKind::ListItem => Self::ListItem,
            BlockKind::Table => Self::Table,
            BlockKind::Figure => Self::Figure,
            BlockKind::Shape => Self::Shape,
            BlockKind::Note => Self::Note,
            BlockKind::Unknown => Self::Unknown,
        }
    }
}

impl From<OverlayKind> for SemanticKind {
    fn from(kind: OverlayKind) -> Self {
        match kind {
            OverlayKind::Header => Self::Header,
            OverlayKind::Footer => Self::Footer,
            OverlayKind::Watermark => Self::Watermark,
            OverlayKind::CommentMarker => Self::CommentMarker,
            OverlayKind::Annotation => Self::Annotation,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticObject {
    pub id: ObjectId,
    pub kind: SemanticKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<Rect>,
    pub z_index: i32,
    pub reading_order: u32,
    pub source: String,
    pub confidence: f32,
    pub text_snippet: String,
    pub text_truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub continuations: Vec<BlockContinuation>,
}

impl SemanticObject {
    fn fragments(&self) -> Vec<(u32, Rect)> {
        self.page
            .zip(self.bbox)
            .into_iter()
            .chain(
                self.continuations
                    .iter()
                    .map(|continuation| (continuation.page, continuation.bbox)),
            )
            .collect()
    }

    fn geometry_on_page(&self, page: u32) -> Option<Rect> {
        self.fragments()
            .into_iter()
            .find(|(number, _)| *number == page)
            .map(|(_, bbox)| bbox)
    }
}

#[derive(Clone, Debug)]
struct Candidate {
    object: SemanticObject,
    search_text: String,
    heading_level: Option<u8>,
    style_id: Option<String>,
    alt_text: Option<String>,
    note_anchor_path: Option<String>,
    is_caption: bool,
    cell_row: Option<u32>,
    cell_col: Option<u32>,
    link_target: Option<String>,
}

impl Candidate {
    fn geometry(&self) -> Option<(u32, Rect)> {
        let page = self.object.page?;
        let bbox = self.object.bbox?;
        Rect::new(bbox.x0, bbox.y0, bbox.x1, bbox.y1)
            .ok()
            .map(|rect| (page, rect))
    }

    fn geometries(&self, pages: Option<PageRange>) -> Vec<(u32, Rect)> {
        self.object
            .fragments()
            .into_iter()
            .filter(|(page, _)| pages.is_none_or(|range| range.contains(*page)))
            .collect()
    }
}

struct LexicalProjection {
    normalized: String,
    tokens: BTreeSet<String>,
}

impl LexicalProjection {
    fn new(text: &str) -> Self {
        let normalized = normalize_lexical(text);
        let tokens = normalized.split_whitespace().map(str::to_owned).collect();
        Self { normalized, tokens }
    }
}

struct QueryLexicalProjection {
    normalized: String,
    tokens: BTreeSet<String>,
    casefolded: Vec<char>,
    normalized_chars: Vec<char>,
}

impl QueryLexicalProjection {
    fn new(text: &str) -> Self {
        let (casefolded, _) = casefold_chars(text);
        let (normalized_chars, _) = normalized_chars_with_map(text);
        let normalized = normalize_lexical(text);
        let tokens = normalized.split_whitespace().map(str::to_owned).collect();
        Self {
            normalized,
            tokens,
            casefolded,
            normalized_chars,
        }
    }
}

enum SpatialIndexSource<'a> {
    InMemory(&'a SpatialSidecarIndex),
    Reader(&'a SpatialSidecarReader),
}

impl SpatialIndexSource<'_> {
    fn page_bounds(&self, page: u32) -> Result<Option<Rect>, DocsightError> {
        match self {
            Self::InMemory(index) => Ok(index.page_bounds(page)),
            Self::Reader(reader) => reader.page_bounds(page),
        }
    }

    fn query_rect(&self, page: u32, rect: Rect) -> Result<Vec<SpatialEntry>, DocsightError> {
        match self {
            Self::InMemory(index) => {
                Ok(index.query_rect(page, rect).into_iter().copied().collect())
            }
            Self::Reader(reader) => reader.query_rect(page, rect),
        }
    }

    fn query_rect_inclusive(
        &self,
        page: u32,
        rect: Rect,
    ) -> Result<Vec<SpatialEntry>, DocsightError> {
        match self {
            Self::InMemory(index) => Ok(index
                .query_rect_inclusive(page, rect)
                .into_iter()
                .copied()
                .collect()),
            Self::Reader(reader) => reader.query_rect_inclusive(page, rect),
        }
    }

    fn nearest_where(
        &self,
        page: u32,
        rect: Rect,
        predicate: impl Fn(&SpatialEntry) -> bool,
    ) -> Result<Vec<SpatialEntry>, DocsightError> {
        match self {
            Self::InMemory(index) => Ok(index
                .nearest_where(page, rect, predicate)
                .into_iter()
                .copied()
                .collect()),
            Self::Reader(reader) => reader.nearest_where(page, rect, predicate),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct CandidateScope {
    include_blocks_and_overlays: bool,
    include_table_cells: bool,
    include_hyperlinks: bool,
    include_struct_captions: bool,
}

impl CandidateScope {
    const PRIMARY: Self = Self {
        include_blocks_and_overlays: true,
        include_table_cells: false,
        include_hyperlinks: false,
        include_struct_captions: false,
    };

    fn for_selector(kind: SelectorKind) -> Self {
        match kind {
            SelectorKind::TableCell => Self {
                include_blocks_and_overlays: false,
                include_table_cells: true,
                include_hyperlinks: false,
                include_struct_captions: false,
            },
            SelectorKind::Hyperlink => Self {
                include_blocks_and_overlays: false,
                include_table_cells: false,
                include_hyperlinks: true,
                include_struct_captions: false,
            },
            SelectorKind::Caption => Self {
                include_blocks_and_overlays: true,
                include_table_cells: false,
                include_hyperlinks: false,
                include_struct_captions: true,
            },
            _ => Self::PRIMARY,
        }
    }

    fn for_query(node: &QueryNode) -> Self {
        let mut scope = Self::PRIMARY;
        collect_query_scope(node, &mut scope);
        scope
    }
}

fn collect_query_scope(node: &QueryNode, scope: &mut CandidateScope) {
    match node {
        QueryNode::Select(selector) => add_selector_scope(selector.kind, scope),
        QueryNode::Spatial {
            selector,
            reference,
            ..
        } => {
            add_selector_scope(selector.kind, scope);
            add_selector_scope(reference.kind, scope);
        }
        QueryNode::DistanceTo { selector, .. } => add_selector_scope(selector.kind, scope),
        QueryNode::Not(inner) => collect_query_scope(inner, scope),
        QueryNode::And(left, right) | QueryNode::Or(left, right) => {
            collect_query_scope(left, scope);
            collect_query_scope(right, scope);
        }
        QueryNode::Scoped { expr, .. } => collect_query_scope(expr, scope),
    }
}

fn add_selector_scope(kind: SelectorKind, scope: &mut CandidateScope) {
    match kind {
        SelectorKind::TableCell => scope.include_table_cells = true,
        SelectorKind::Hyperlink => scope.include_hyperlinks = true,
        SelectorKind::Caption => scope.include_struct_captions = true,
        _ => {}
    }
}

struct CaptionInfo {
    block_ids: BTreeSet<ObjectId>,
    struct_candidates: Vec<Candidate>,
}

struct CaptionEntry {
    id: ObjectId,
    geometries: Vec<(u32, Rect)>,
    projection: LexicalProjection,
}

struct CandidateIndex<'a> {
    document: &'a Document,
    spatial: Option<SpatialIndexSource<'a>>,
    caption_info: Option<CaptionInfo>,
    page_max_orders: FxHashMap<u32, u32>,
}

impl<'a> CandidateIndex<'a> {
    fn new(document: &'a Document, spatial: Option<SpatialIndexSource<'a>>) -> Self {
        Self {
            document,
            spatial,
            caption_info: None,
            page_max_orders: FxHashMap::default(),
        }
    }

    fn validate_object_count(&self) -> Result<usize, DocsightError> {
        let overlays = self
            .document
            .pages
            .iter()
            .try_fold(0_usize, |total, page| {
                total
                    .checked_add(page.overlays.len())
                    .ok_or_else(|| DocsightError::ResourceLimit {
                        resource: "semantic viewport objects".to_owned(),
                        limit: usize::MAX as u64,
                    })
            })?;
        self.document
            .blocks
            .len()
            .checked_add(overlays)
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "semantic viewport objects".to_owned(),
                limit: usize::MAX as u64,
            })
    }

    fn ensure_caption_info(&mut self) -> Result<&CaptionInfo, DocsightError> {
        if self.caption_info.is_none() {
            let built = build_caption_info(self.document, &mut self.page_max_orders)?;
            self.caption_info = Some(built);
        }
        let info = self.caption_info.get_or_insert_with(|| CaptionInfo {
            block_ids: BTreeSet::new(),
            struct_candidates: Vec::new(),
        });
        Ok(info)
    }

    fn has_pdf_caption_evidence(&mut self) -> Result<bool, DocsightError> {
        let has_struct_caption = {
            let info = self.ensure_caption_info()?;
            !info.block_ids.is_empty() || !info.struct_candidates.is_empty()
        };
        if has_struct_caption {
            return Ok(true);
        }
        Ok(self.document.blocks.iter().any(|block| {
            block.kind == BlockKind::Paragraph
                && matches!(
                    &block.content,
                    BlockContent::Paragraph(paragraph)
                        if paragraph
                            .style_id
                            .as_deref()
                            .is_some_and(|style| style.eq_ignore_ascii_case("caption"))
                )
        }))
    }

    fn page_max_block_order(&mut self, page_number: u32) -> u32 {
        let document = self.document;
        *self.page_max_orders.entry(page_number).or_insert_with(|| {
            document
                .blocks_on_page(page_number)
                .map(|block| block.reading_order)
                .max()
                .unwrap_or(0)
        })
    }

    fn overlay_reading_order(
        &mut self,
        page_number: u32,
        overlay_index: usize,
    ) -> Result<u32, DocsightError> {
        let max_order = self.page_max_block_order(page_number);
        let index = u32::try_from(overlay_index + 1).map_err(|_| DocsightError::ResourceLimit {
            resource: "page overlays".to_owned(),
            limit: u64::from(u32::MAX),
        })?;
        max_order
            .checked_add(index)
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "page overlay reading order".to_owned(),
                limit: u64::from(u32::MAX),
            })
    }

    fn link_reading_order(
        &mut self,
        page_number: u32,
        link_index_on_page: usize,
    ) -> Result<u32, DocsightError> {
        let max_order = self.page_max_block_order(page_number);
        let overlay_count = self
            .document
            .page(page_number)
            .map(|page| page.overlays.len())
            .unwrap_or(0);
        let offset = overlay_count
            .checked_add(link_index_on_page)
            .and_then(|value| value.checked_add(1))
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "page floating object reading order".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        max_order
            .checked_add(offset)
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "page floating object reading order".to_owned(),
                limit: u64::from(u32::MAX),
            })
    }

    fn is_caption_block(&self, block: &Block) -> bool {
        if block.kind != BlockKind::Paragraph {
            return false;
        }
        let style_caption = matches!(
            &block.content,
            BlockContent::Paragraph(paragraph)
                if paragraph
                    .style_id
                    .as_deref()
                    .is_some_and(|style| style.eq_ignore_ascii_case("caption"))
        );
        style_caption
            || self
                .caption_info
                .as_ref()
                .is_some_and(|info| info.block_ids.contains(&block.id))
    }

    fn candidate_from_block(&self, block: &Block) -> Candidate {
        candidate_from_block_with_caption(block, self.is_caption_block(block))
    }

    fn collect_selector_candidates(
        &mut self,
        pages: Option<PageRange>,
        selector: &Selector,
    ) -> Result<Vec<Candidate>, DocsightError> {
        let _ = self.validate_object_count()?;
        if selector.kind == SelectorKind::Caption {
            let _ = self.ensure_caption_info()?;
        }
        let scope = CandidateScope::for_selector(selector.kind);
        let mut entries = Vec::new();
        if scope.include_blocks_and_overlays {
            for block in &self.document.blocks {
                if pages.is_some_and(|range| !block_occupies_range(block, range)) {
                    continue;
                }
                let is_caption = self.is_caption_block(block);
                if !block_matches_selector(block, is_caption, selector) {
                    continue;
                }
                entries.push(candidate_from_block_with_caption(block, is_caption));
            }
            for page in &self.document.pages {
                if pages.is_some_and(|range| !range.contains(page.number)) {
                    continue;
                }
                for (index, overlay) in page.overlays.iter().enumerate() {
                    if !overlay_matches_selector(overlay, selector) {
                        continue;
                    }
                    let reading_order = self.overlay_reading_order(page.number, index)?;
                    entries.push(candidate_from_overlay(overlay, reading_order));
                }
            }
        }
        if scope.include_struct_captions
            && let Some(info) = &self.caption_info
        {
            for caption in &info.struct_candidates {
                if pages.is_some_and(|range| {
                    caption.object.page.is_none_or(|page| !range.contains(page))
                }) {
                    continue;
                }
                if candidate_matches_selector(caption, selector) {
                    entries.push(caption.clone());
                }
            }
        }
        if scope.include_table_cells {
            visit_table_cells(&self.document.blocks, |table, cell| {
                let cell_page = cell.page.or(table.page);
                if pages.is_some_and(|range| !cell_occupies_range(cell_page, cell, range)) {
                    return Ok(());
                }
                if !table_cell_matches_selector(table, cell, selector) {
                    return Ok(());
                }
                entries.push(candidate_from_table_cell(table, cell));
                Ok(())
            })?;
        }
        if scope.include_hyperlinks {
            let mut per_page_counts: FxHashMap<u32, usize> = FxHashMap::default();
            for link in &self.document.links {
                let page_number = link.page.unwrap_or(0);
                let link_index = *per_page_counts
                    .entry(page_number)
                    .and_modify(|count| *count += 1)
                    .or_insert(0);
                if pages.is_some_and(|range| link.page.is_none_or(|page| !range.contains(page))) {
                    continue;
                }
                if !hyperlink_matches_selector(link, selector) {
                    continue;
                }
                let reading_order = self.link_reading_order(page_number, link_index)?;
                entries.push(candidate_from_hyperlink(link, reading_order));
            }
        }
        entries.sort_by(canonical_candidate_cmp);
        Ok(entries)
    }

    fn collect_universe(
        &mut self,
        pages: Option<PageRange>,
        scope: CandidateScope,
    ) -> Result<Vec<Candidate>, DocsightError> {
        let _ = self.validate_object_count()?;
        if scope.include_struct_captions {
            let _ = self.ensure_caption_info()?;
        }
        let mut entries = Vec::new();
        if scope.include_blocks_and_overlays {
            for block in &self.document.blocks {
                if pages.is_some_and(|range| !block_occupies_range(block, range)) {
                    continue;
                }
                entries.push(self.candidate_from_block(block));
            }
            for page in &self.document.pages {
                if pages.is_some_and(|range| !range.contains(page.number)) {
                    continue;
                }
                for (index, overlay) in page.overlays.iter().enumerate() {
                    let reading_order = self.overlay_reading_order(page.number, index)?;
                    entries.push(candidate_from_overlay(overlay, reading_order));
                }
            }
        }
        if scope.include_struct_captions
            && let Some(info) = &self.caption_info
        {
            for caption in &info.struct_candidates {
                if pages.is_some_and(|range| {
                    caption.object.page.is_none_or(|page| !range.contains(page))
                }) {
                    continue;
                }
                entries.push(caption.clone());
            }
        }
        if scope.include_table_cells {
            visit_table_cells(&self.document.blocks, |table, cell| {
                let cell_page = cell.page.or(table.page);
                if pages.is_some_and(|range| !cell_occupies_range(cell_page, cell, range)) {
                    return Ok(());
                }
                entries.push(candidate_from_table_cell(table, cell));
                Ok(())
            })?;
        }
        if scope.include_hyperlinks {
            let mut per_page_counts: FxHashMap<u32, usize> = FxHashMap::default();
            for link in &self.document.links {
                let page_number = link.page.unwrap_or(0);
                let link_index = *per_page_counts
                    .entry(page_number)
                    .and_modify(|count| *count += 1)
                    .or_insert(0);
                if pages.is_some_and(|range| link.page.is_none_or(|page| !range.contains(page))) {
                    continue;
                }
                let reading_order = self.link_reading_order(page_number, link_index)?;
                entries.push(candidate_from_hyperlink(link, reading_order));
            }
        }
        entries.sort_by(canonical_candidate_cmp);
        Ok(entries)
    }

    fn collect_matching_candidates(
        &mut self,
        pages: Option<PageRange>,
        mut filter: impl FnMut(SemanticKind, Option<&str>, Option<u8>, Option<&str>, &str) -> bool,
    ) -> Result<Vec<Candidate>, DocsightError> {
        let _ = self.validate_object_count()?;
        let mut entries = Vec::new();
        for block in &self.document.blocks {
            if pages.is_some_and(|range| !block_occupies_range(block, range)) {
                continue;
            }
            let (heading_level, style_id, alt_text, _) = block_meta(block);
            let kind: SemanticKind = block.kind.into();
            if !filter(kind, style_id, heading_level, alt_text, "") {
                continue;
            }
            entries.push(self.candidate_from_block(block));
        }
        for page in &self.document.pages {
            if pages.is_some_and(|range| !range.contains(page.number)) {
                continue;
            }
            for (index, overlay) in page.overlays.iter().enumerate() {
                let kind: SemanticKind = overlay.kind.into();
                if !filter(kind, None, None, None, &overlay.text) {
                    continue;
                }
                let reading_order = self.overlay_reading_order(page.number, index)?;
                entries.push(candidate_from_overlay(overlay, reading_order));
            }
        }
        entries.sort_by(canonical_candidate_cmp);
        Ok(entries)
    }

    fn collect_by_kind(
        &mut self,
        pages: Option<PageRange>,
        kind: Option<SemanticKind>,
    ) -> Result<Vec<Candidate>, DocsightError> {
        match kind {
            Some(SemanticKind::TableCell) => {
                let _ = self.validate_object_count()?;
                let mut entries = Vec::new();
                visit_table_cells(&self.document.blocks, |table, cell| {
                    let cell_page = cell.page.or(table.page);
                    if pages.is_some_and(|range| !cell_occupies_range(cell_page, cell, range)) {
                        return Ok(());
                    }
                    entries.push(candidate_from_table_cell(table, cell));
                    Ok(())
                })?;
                entries.sort_by(canonical_candidate_cmp);
                Ok(entries)
            }
            Some(SemanticKind::Hyperlink) => {
                let _ = self.validate_object_count()?;
                let mut entries = Vec::new();
                let mut per_page_counts: FxHashMap<u32, usize> = FxHashMap::default();
                for link in &self.document.links {
                    let page_number = link.page.unwrap_or(0);
                    let link_index = *per_page_counts
                        .entry(page_number)
                        .and_modify(|count| *count += 1)
                        .or_insert(0);
                    if pages.is_some_and(|range| link.page.is_none_or(|page| !range.contains(page)))
                    {
                        continue;
                    }
                    let reading_order = self.link_reading_order(page_number, link_index)?;
                    entries.push(candidate_from_hyperlink(link, reading_order));
                }
                entries.sort_by(canonical_candidate_cmp);
                Ok(entries)
            }
            _ => self.collect_matching_candidates(pages, |cand_kind, _, _, _, _| {
                kind.is_none_or(|wanted| cand_kind == wanted)
            }),
        }
    }

    fn candidates_on_pages(&mut self, pages: PageRange) -> Result<Vec<Candidate>, DocsightError> {
        self.collect_matching_candidates(Some(pages), |_, _, _, _, _| true)
    }

    fn find_primary_by_id(&mut self, object_id: &str) -> Result<Option<Candidate>, DocsightError> {
        if let Some(block) = self
            .document
            .blocks
            .iter()
            .find(|block| block.id.as_str() == object_id)
        {
            return Ok(Some(self.candidate_from_block(block)));
        }
        for page in &self.document.pages {
            if let Some((index, overlay)) = page
                .overlays
                .iter()
                .enumerate()
                .find(|(_, overlay)| overlay.id.as_str() == object_id)
            {
                let order = self.overlay_reading_order(page.number, index)?;
                return Ok(Some(candidate_from_overlay(overlay, order)));
            }
        }
        Ok(None)
    }

    fn find_any_by_id(&mut self, object_id: &str) -> Result<Option<Candidate>, DocsightError> {
        if let Some(found) = self.find_primary_by_id(object_id)? {
            return Ok(Some(found));
        }
        let mut cell_match = None;
        visit_table_cells(&self.document.blocks, |table, cell| {
            if cell_match.is_none() && cell.id.as_str() == object_id {
                cell_match = Some(candidate_from_table_cell(table, cell));
            }
            Ok(())
        })?;
        if cell_match.is_some() {
            return Ok(cell_match);
        }
        let mut per_page_counts: FxHashMap<u32, usize> = FxHashMap::default();
        for link in &self.document.links {
            let page_number = link.page.unwrap_or(0);
            let link_index = *per_page_counts
                .entry(page_number)
                .and_modify(|count| *count += 1)
                .or_insert(0);
            if link.id.as_str() == object_id {
                let order = self.link_reading_order(page_number, link_index)?;
                return Ok(Some(candidate_from_hyperlink(link, order)));
            }
        }
        if let Some(info) = &self.caption_info
            && let Some(caption) = info
                .struct_candidates
                .iter()
                .find(|candidate| candidate.object.id.as_str() == object_id)
        {
            return Ok(Some(caption.clone()));
        }
        Ok(None)
    }

    fn find_parent_heading(&self, target: &Candidate) -> Option<Candidate> {
        let target_key = (
            target.object.page.unwrap_or(u32::MAX),
            target.object.reading_order,
            target.object.id,
        );
        let target_level = target.heading_level;
        self.document
            .blocks
            .iter()
            .filter(|block| {
                block.kind == BlockKind::Heading
                    && canonical_block_key(block) < target_key
                    && target_level.is_none_or(|tlevel| match &block.content {
                        BlockContent::Heading(heading) => heading.level < tlevel,
                        _ => false,
                    })
            })
            .max_by_key(|block| canonical_block_key(block))
            .map(|block| self.candidate_from_block(block))
    }

    fn find_boundary_neighbors(
        &mut self,
        first_key: (u32, u32, ObjectId),
        last_key: (u32, u32, ObjectId),
    ) -> Result<BoundaryNeighbors, DocsightError> {
        let mut parent_heading: Option<&Block> = None;
        let mut prev_block: Option<&Block> = None;
        let mut next_block: Option<&Block> = None;
        for block in &self.document.blocks {
            let key = canonical_block_key(block);
            if key < first_key {
                if prev_block.is_none_or(|prev| key > canonical_block_key(prev)) {
                    prev_block = Some(block);
                }
                if block.kind == BlockKind::Heading
                    && parent_heading.is_none_or(|prev| key > canonical_block_key(prev))
                {
                    parent_heading = Some(block);
                }
            } else if key > last_key
                && next_block.is_none_or(|next| key < canonical_block_key(next))
            {
                next_block = Some(block);
            }
        }
        let mut prev_cand = prev_block.map(|block| self.candidate_from_block(block));
        let mut next_cand = next_block.map(|block| self.candidate_from_block(block));
        for page in &self.document.pages {
            for (index, overlay) in page.overlays.iter().enumerate() {
                let order = self.overlay_reading_order(page.number, index)?;
                let key = (overlay.page, order, overlay.id);
                if key < first_key
                    && prev_cand.as_ref().is_none_or(|prev| {
                        key > (
                            prev.object.page.unwrap_or(u32::MAX),
                            prev.object.reading_order,
                            prev.object.id,
                        )
                    })
                {
                    prev_cand = Some(candidate_from_overlay(overlay, order));
                } else if key > last_key
                    && next_cand.as_ref().is_none_or(|next| {
                        key < (
                            next.object.page.unwrap_or(u32::MAX),
                            next.object.reading_order,
                            next.object.id,
                        )
                    })
                {
                    next_cand = Some(candidate_from_overlay(overlay, order));
                }
            }
        }
        Ok(BoundaryNeighbors {
            parent_heading: parent_heading.map(|block| self.candidate_from_block(block)),
            previous: prev_cand,
            next: next_cand,
        })
    }

    fn collect_caption_entries(&mut self) -> Result<Vec<CaptionEntry>, DocsightError> {
        if !self.document.structure_tree.is_empty() {
            let _ = self.ensure_caption_info()?;
        }
        let mut entries = self
            .document
            .blocks
            .iter()
            .filter(|block| self.is_caption_block(block))
            .map(|block| {
                let text = block.text();
                CaptionEntry {
                    id: block.id,
                    geometries: block.fragments().collect(),
                    projection: LexicalProjection::new(&text),
                }
            })
            .collect::<Vec<_>>();
        if let Some(info) = &self.caption_info {
            for caption in &info.struct_candidates {
                entries.push(CaptionEntry {
                    id: caption.object.id,
                    geometries: caption.geometries(None),
                    projection: LexicalProjection::new(&caption.search_text),
                });
            }
        }
        Ok(entries)
    }

    fn execute_relation(
        &self,
        selected: &[Candidate],
        references: &[Candidate],
        pages: Option<PageRange>,
        operator: SpatialOperator,
        unavailable: &mut BTreeSet<String>,
    ) -> Result<Vec<QueryMatch>, DocsightError> {
        execute_relation_filtered(
            selected,
            references,
            pages,
            operator,
            self.spatial.as_ref(),
            unavailable,
        )
    }
}

fn build_caption_info(
    document: &Document,
    page_max_orders: &mut FxHashMap<u32, u32>,
) -> Result<CaptionInfo, DocsightError> {
    let mut block_ids = BTreeSet::new();
    let mut struct_candidates = Vec::new();
    if document.structure_tree.is_empty() {
        return Ok(CaptionInfo {
            block_ids,
            struct_candidates,
        });
    }
    let mut stack: Vec<&StructureNode> = document.structure_tree.iter().rev().collect();
    let mut ordinal = 0_usize;
    let mut per_page_ordinals: FxHashMap<u32, usize> = FxHashMap::default();
    while let Some(node) = stack.pop() {
        if node.role.eq_ignore_ascii_case("caption") {
            let text = node
                .actual_text
                .as_deref()
                .or(node.alt_text.as_deref())
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let matched_block_id = match (node.page, text) {
                (Some(page), Some(expected)) => {
                    let mut matches = document.blocks.iter().filter(|block| {
                        block.kind == BlockKind::Paragraph
                            && block.page == Some(page)
                            && block.text().trim() == expected
                    });
                    match (matches.next(), matches.next()) {
                        (Some(first), None) => Some(first.id),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(block_id) = matched_block_id {
                block_ids.insert(block_id);
            } else {
                let source_path = format!("pdf::struct_tree::caption[{ordinal}]");
                let id = ObjectId::new("cap", &document.sha256, &source_path)?;
                let caption_text = text.unwrap_or("").to_owned();
                let (text_snippet, text_truncated) = semantic_snippet(&caption_text);
                let reading_order = match node.page {
                    Some(page) => {
                        let page_ord = *per_page_ordinals
                            .entry(page)
                            .and_modify(|count| *count += 1)
                            .or_insert(0);
                        let max_order = *page_max_orders.entry(page).or_insert_with(|| {
                            document
                                .blocks_on_page(page)
                                .map(|block| block.reading_order)
                                .max()
                                .unwrap_or(0)
                        });
                        let overlay_count = document
                            .page(page)
                            .map(|record| record.overlays.len())
                            .unwrap_or(0);
                        let link_count = document
                            .links
                            .iter()
                            .filter(|link| link.page == Some(page))
                            .count();
                        let offset = overlay_count
                            .checked_add(link_count)
                            .and_then(|value| value.checked_add(page_ord))
                            .and_then(|value| value.checked_add(1))
                            .and_then(|value| u32::try_from(value).ok())
                            .ok_or_else(|| DocsightError::ResourceLimit {
                                resource: "caption reading order".to_owned(),
                                limit: u64::from(u32::MAX),
                            })?;
                        max_order.checked_add(offset).ok_or_else(|| {
                            DocsightError::ResourceLimit {
                                resource: "caption reading order".to_owned(),
                                limit: u64::from(u32::MAX),
                            }
                        })?
                    }
                    None => u32::try_from(ordinal).map_err(|_| DocsightError::ResourceLimit {
                        resource: "caption reading order".to_owned(),
                        limit: u64::from(u32::MAX),
                    })?,
                };
                struct_candidates.push(Candidate {
                    object: SemanticObject {
                        id,
                        kind: SemanticKind::Paragraph,
                        page: node.page,
                        bbox: None,
                        z_index: 0,
                        reading_order,
                        source: source_path,
                        confidence: 1.0,
                        text_snippet,
                        text_truncated,
                        continuations: Vec::new(),
                    },
                    search_text: caption_text,
                    heading_level: None,
                    style_id: None,
                    alt_text: node.alt_text.clone(),
                    note_anchor_path: None,
                    is_caption: true,
                    cell_row: None,
                    cell_col: None,
                    link_target: None,
                });
            }
            ordinal = ordinal
                .checked_add(1)
                .ok_or_else(|| DocsightError::ResourceLimit {
                    resource: "caption structure nodes".to_owned(),
                    limit: usize::MAX as u64,
                })?;
        }
        for child in node.children.iter().rev() {
            stack.push(child);
        }
    }
    Ok(CaptionInfo {
        block_ids,
        struct_candidates,
    })
}

fn visit_table_cells<'a>(
    blocks: &'a [Block],
    mut visit: impl FnMut(&'a Block, &'a TableCell) -> Result<(), DocsightError>,
) -> Result<(), DocsightError> {
    let mut stack: Vec<(&'a Block, usize)> = blocks.iter().rev().map(|block| (block, 0)).collect();
    while let Some((block, depth)) = stack.pop() {
        if depth > MAX_DQL_DEPTH {
            return Err(DocsightError::ResourceLimit {
                resource: "DQL nested table depth".to_owned(),
                limit: MAX_DQL_DEPTH as u64,
            });
        }
        if let BlockContent::Table(table) = &block.content {
            for cell in &table.cells {
                visit(block, cell)?;
                for nested in cell.blocks.iter().rev() {
                    stack.push((nested, depth + 1));
                }
            }
        }
    }
    Ok(())
}

fn cell_occupies_range(cell_page: Option<u32>, cell: &TableCell, pages: PageRange) -> bool {
    cell_page.is_some_and(|page| pages.contains(page))
        || cell
            .continuations
            .iter()
            .any(|continuation| pages.contains(continuation.page))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SelectorKind {
    Object,
    Paragraph,
    Heading,
    ListItem,
    Table,
    Figure,
    Shape,
    Note,
    Unknown,
    Header,
    Footer,
    Watermark,
    CommentMarker,
    Annotation,
    Caption,
    TableCell,
    Hyperlink,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IntComparison {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
}

impl IntComparison {
    fn matches(self, actual: u32, expected: u32) -> bool {
        match self {
            Self::Eq => actual == expected,
            Self::Lt => actual < expected,
            Self::Le => actual <= expected,
            Self::Gt => actual > expected,
            Self::Ge => actual >= expected,
        }
    }
}

#[derive(Clone, Debug)]
struct CompiledRegex {
    pattern: String,
    regex: Regex,
}

impl PartialEq for CompiledRegex {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern
    }
}

#[derive(Clone, Debug, PartialEq)]
enum SelectorFilter {
    HeadingLevelAtMost(u8),
    ConfidenceGreaterThan(f32),
    AltEquals(String),
    StyleEquals(String),
    Row(IntComparison, u32),
    Col(IntComparison, u32),
}

#[derive(Clone, Debug, PartialEq)]
struct Selector {
    kind: SelectorKind,
    filters: Vec<SelectorFilter>,
    contains: Vec<String>,
    matches: Vec<CompiledRegex>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SpatialOperator {
    Above,
    Below,
    Inside,
    Overlaps,
    Nearest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DistanceComparison {
    LessThan,
    LessThanOrEqual,
}

#[derive(Clone, Debug, PartialEq)]
enum QueryNode {
    Select(Selector),
    Spatial {
        selector: Selector,
        operator: SpatialOperator,
        reference: Selector,
    },
    DistanceTo {
        selector: Selector,
        reference_id: String,
        comparison: DistanceComparison,
        distance_pt: f32,
    },
    Not(Box<QueryNode>),
    And(Box<QueryNode>, Box<QueryNode>),
    Or(Box<QueryNode>, Box<QueryNode>),
    Scoped {
        pages: PageRange,
        expr: Box<QueryNode>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PageRange {
    pub start: u32,
    pub end: u32,
}

impl PageRange {
    pub fn new(start: u32, end: u32) -> Result<Self, DocsightError> {
        if start == 0 || end == 0 || start > end {
            return Err(DocsightError::InvalidArgument {
                message: "page range must use 1-based inclusive pages with start not after end"
                    .to_owned(),
            });
        }
        Ok(Self { start, end })
    }

    pub fn contains(self, page: u32) -> bool {
        page >= self.start && page <= self.end
    }

    fn intersect(self, other: Self) -> Option<Self> {
        let start = self.start.max(other.start);
        let end = self.end.min(other.end);
        (start <= end).then_some(Self { start, end })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryRelation {
    Above,
    Below,
    Inside,
    Overlaps,
    Nearest,
    DistanceTo,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpatialRelation {
    pub kind: QueryRelation,
    pub anchor: ObjectId,
    pub distance_pt: f64,
    pub matching_anchor_count: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueryMatch {
    pub object: SemanticObject,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relation: Option<SpatialRelation>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpatialQueryResult {
    pub query: String,
    pub total_matches: usize,
    pub geometry_unavailable_objects: usize,
    pub matches: Vec<QueryMatch>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpatialQueryExecution {
    pub result: SpatialQueryResult,
    pub warnings: Vec<Diagnostic>,
}

pub fn execute_spatial_query(
    document: &Document,
    query: &str,
) -> Result<SpatialQueryExecution, DocsightError> {
    execute_spatial_query_inner(document, query, None)
}

pub fn execute_spatial_query_with_index(
    document: &Document,
    query: &str,
    spatial_index: &SpatialSidecarIndex,
) -> Result<SpatialQueryExecution, DocsightError> {
    spatial_index.verify_document_sha256(&document.sha256)?;
    execute_spatial_query_inner(
        document,
        query,
        Some(SpatialIndexSource::InMemory(spatial_index)),
    )
}

pub fn execute_spatial_query_with_reader(
    document: &Document,
    query: &str,
    spatial_reader: &SpatialSidecarReader,
) -> Result<SpatialQueryExecution, DocsightError> {
    spatial_reader.verify_document_sha256(&document.sha256)?;
    spatial_reader.verify_checksum()?;
    execute_spatial_query_inner(
        document,
        query,
        Some(SpatialIndexSource::Reader(spatial_reader)),
    )
}

fn execute_spatial_query_inner(
    document: &Document,
    query: &str,
    spatial_index: Option<SpatialIndexSource<'_>>,
) -> Result<SpatialQueryExecution, DocsightError> {
    let expression = parse_query(query)?;
    let mut index = CandidateIndex::new(document, spatial_index);
    if document.format == DocumentFormat::Pdf
        && expression_uses_caption(&expression)
        && !index.has_pdf_caption_evidence()?
    {
        return Err(DocsightError::UnsupportedFeature {
            feature: "DQL caption selector for PDF documents".to_owned(),
        });
    }
    let universe_scope = CandidateScope::for_query(&expression);
    let mut unavailable = BTreeSet::new();
    let matched_map = eval_query_node(
        &mut index,
        &expression,
        None,
        universe_scope,
        &mut unavailable,
    )?;
    let mut matches = matched_map.into_values().collect::<Vec<_>>();
    matches.sort_by(query_match_cmp);
    let total_matches = matches.len();
    let geometry_unavailable_objects = unavailable.len();
    let warnings = if geometry_unavailable_objects == 0 {
        Vec::new()
    } else {
        vec![Diagnostic::warning(
            "SPATIAL_GEOMETRY_UNAVAILABLE",
            format!(
                "{geometry_unavailable_objects} selected object(s) had no canonical page geometry"
            ),
            "objects without page-point geometry were excluded from spatial relation evaluation",
        )]
    };
    Ok(SpatialQueryExecution {
        result: SpatialQueryResult {
            query: query.to_owned(),
            total_matches,
            geometry_unavailable_objects,
            matches,
        },
        warnings,
    })
}

fn eval_query_node(
    index: &mut CandidateIndex<'_>,
    node: &QueryNode,
    pages: Option<PageRange>,
    universe_scope: CandidateScope,
    unavailable: &mut BTreeSet<String>,
) -> Result<BTreeMap<ObjectId, QueryMatch>, DocsightError> {
    match node {
        QueryNode::Select(selector) => {
            let selected = index.collect_selector_candidates(pages, selector)?;
            Ok(selected
                .into_iter()
                .map(|candidate| {
                    let id = candidate.object.id;
                    (
                        id,
                        QueryMatch {
                            object: candidate.object,
                            relation: None,
                        },
                    )
                })
                .collect())
        }
        QueryNode::Spatial {
            selector,
            operator,
            reference,
        } => {
            let selected = index.collect_selector_candidates(pages, selector)?;
            let references = index.collect_selector_candidates(None, reference)?;
            let matches =
                index.execute_relation(&selected, &references, pages, *operator, unavailable)?;
            Ok(matches
                .into_iter()
                .map(|matched| (matched.object.id, matched))
                .collect())
        }
        QueryNode::DistanceTo {
            selector,
            reference_id,
            comparison,
            distance_pt,
        } => {
            let reference = index.find_any_by_id(reference_id)?.ok_or_else(|| {
                DocsightError::ObjectNotFound {
                    object: reference_id.clone(),
                }
            })?;
            let selected = index.collect_selector_candidates(pages, selector)?;
            let matches = execute_distance_to_filtered(
                &selected,
                &reference,
                pages,
                *comparison,
                *distance_pt,
                unavailable,
            )?;
            Ok(matches
                .into_iter()
                .map(|matched| (matched.object.id, matched))
                .collect())
        }
        QueryNode::Scoped {
            pages: node_pages,
            expr,
        } => {
            let effective_pages = match pages {
                Some(outer) => match outer.intersect(*node_pages) {
                    Some(intersection) => Some(intersection),
                    None => return Ok(BTreeMap::new()),
                },
                None => Some(*node_pages),
            };
            eval_query_node(index, expr, effective_pages, universe_scope, unavailable)
        }
        QueryNode::And(left, right) => {
            let left_map = eval_query_node(index, left, pages, universe_scope, unavailable)?;
            let mut right_map = eval_query_node(index, right, pages, universe_scope, unavailable)?;
            let mut out = BTreeMap::new();
            for (id, left_match) in left_map {
                if let Some(right_match) = right_map.remove(&id) {
                    out.insert(
                        id,
                        QueryMatch {
                            object: left_match.object,
                            relation: left_match.relation.or(right_match.relation),
                        },
                    );
                }
            }
            Ok(out)
        }
        QueryNode::Or(left, right) => {
            let mut out = eval_query_node(index, left, pages, universe_scope, unavailable)?;
            let right_map = eval_query_node(index, right, pages, universe_scope, unavailable)?;
            for (id, right_match) in right_map {
                out.entry(id)
                    .and_modify(|existing| {
                        if existing.relation.is_none() {
                            existing.relation = right_match.relation.clone();
                        }
                    })
                    .or_insert(right_match);
            }
            Ok(out)
        }
        QueryNode::Not(inner) => {
            let excluded = eval_query_node(index, inner, pages, universe_scope, unavailable)?;
            let universe = index.collect_universe(pages, universe_scope)?;
            Ok(universe
                .into_iter()
                .filter(|candidate| !excluded.contains_key(&candidate.object.id))
                .map(|candidate| {
                    let id = candidate.object.id;
                    (
                        id,
                        QueryMatch {
                            object: candidate.object,
                            relation: None,
                        },
                    )
                })
                .collect())
        }
    }
}

fn expression_uses_caption(expression: &QueryNode) -> bool {
    match expression {
        QueryNode::Select(selector) => selector.kind == SelectorKind::Caption,
        QueryNode::Spatial {
            selector,
            reference,
            ..
        } => selector.kind == SelectorKind::Caption || reference.kind == SelectorKind::Caption,
        QueryNode::DistanceTo { selector, .. } => selector.kind == SelectorKind::Caption,
        QueryNode::Not(inner) | QueryNode::Scoped { expr: inner, .. } => {
            expression_uses_caption(inner)
        }
        QueryNode::And(left, right) | QueryNode::Or(left, right) => {
            expression_uses_caption(left) || expression_uses_caption(right)
        }
    }
}

fn execute_relation_filtered(
    selected: &[Candidate],
    references: &[Candidate],
    pages: Option<PageRange>,
    operator: SpatialOperator,
    spatial_index: Option<&SpatialIndexSource<'_>>,
    unavailable: &mut BTreeSet<String>,
) -> Result<Vec<QueryMatch>, DocsightError> {
    if spatial_index.is_none() {
        let _ = selected
            .len()
            .checked_mul(references.len())
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "DQL spatial comparisons".to_owned(),
                limit: usize::MAX as u64,
            })?;
    }
    let geometric_references = references
        .iter()
        .filter_map(|candidate| {
            let geometries = candidate.geometries(None);
            if geometries.is_empty() {
                unavailable.insert(candidate.object.id.to_string());
                return None;
            }
            Some((candidate, geometries))
        })
        .collect::<Vec<_>>();

    if let Some(spatial_index) = spatial_index {
        let mut ref_by_id: FxHashMap<ObjectId, usize> = FxHashMap::default();
        let mut refs_by_page: FxHashMap<u32, Vec<usize>> = FxHashMap::default();
        let mut unindexed_refs_by_page: FxHashMap<u32, Vec<usize>> = FxHashMap::default();
        for (ref_idx, (reference, ref_geometries)) in geometric_references.iter().enumerate() {
            let is_unindexed = reference.object.kind == SemanticKind::TableCell;
            if !is_unindexed {
                ref_by_id.insert(reference.object.id, ref_idx);
            }
            let mut seen_pages = BTreeSet::new();
            for &(page, _) in ref_geometries {
                if seen_pages.insert(page) {
                    refs_by_page.entry(page).or_default().push(ref_idx);
                }
                if is_unindexed {
                    unindexed_refs_by_page
                        .entry(page)
                        .or_default()
                        .push(ref_idx);
                }
            }
        }
        let mut out = Vec::new();
        for candidate in selected {
            let geometries = candidate.geometries(pages);
            if geometries.is_empty() {
                unavailable.insert(candidate.object.id.to_string());
                continue;
            }
            let (matching_anchor_count, best) = if operator == SpatialOperator::Nearest {
                let mut shared_count = 0_usize;
                let mut seen_shared = BTreeSet::new();
                for &(page, _) in &geometries {
                    if let Some(page_refs) = refs_by_page.get(&page) {
                        for &ref_idx in page_refs {
                            if geometric_references[ref_idx].0.object.id != candidate.object.id
                                && seen_shared.insert(ref_idx)
                            {
                                shared_count += 1;
                            }
                        }
                    }
                }
                if shared_count == 0 {
                    continue;
                }
                let mut best: Option<(&Candidate, f64)> = None;
                for &(page, bbox) in &geometries {
                    if !ref_by_id.is_empty() {
                        let hits = spatial_index.nearest_where(page, bbox, |entry| {
                            entry.object_id != candidate.object.id
                                && ref_by_id.contains_key(&entry.object_id)
                        })?;
                        for hit in hits {
                            if let Some(&ref_idx) = ref_by_id.get(&hit.object_id) {
                                let reference = geometric_references[ref_idx].0;
                                let distance = rect_distance(bbox, hit.bbox);
                                let replace = match best {
                                    None => true,
                                    Some((prev_ref, prev_dist)) => distance
                                        .total_cmp(&prev_dist)
                                        .then_with(|| canonical_candidate_cmp(reference, prev_ref))
                                        .is_lt(),
                                };
                                if replace {
                                    best = Some((reference, distance));
                                }
                            }
                        }
                    }
                    if let Some(page_unindexed) = unindexed_refs_by_page.get(&page) {
                        for &ref_idx in page_unindexed {
                            let (reference, ref_geoms) = &geometric_references[ref_idx];
                            if reference.object.id == candidate.object.id {
                                continue;
                            }
                            for &(ref_page, ref_bbox) in ref_geoms {
                                if ref_page != page {
                                    continue;
                                }
                                let distance = rect_distance(bbox, ref_bbox);
                                let replace = match best {
                                    None => true,
                                    Some((prev_ref, prev_dist)) => distance
                                        .total_cmp(&prev_dist)
                                        .then_with(|| canonical_candidate_cmp(reference, prev_ref))
                                        .is_lt(),
                                };
                                if replace {
                                    best = Some((reference, distance));
                                }
                            }
                        }
                    }
                }
                (shared_count, best)
            } else {
                let mut per_ref: BTreeMap<usize, f64> = BTreeMap::new();
                for &(page, bbox) in &geometries {
                    if !ref_by_id.is_empty() {
                        let query_rect = spatial_query_rect(spatial_index, page, bbox, operator)?;
                        let hits = match query_rect {
                            Some(rect) if operator == SpatialOperator::Overlaps => {
                                spatial_index.query_rect(page, rect)?
                            }
                            Some(rect) => spatial_index.query_rect_inclusive(page, rect)?,
                            None => Vec::new(),
                        };
                        for hit in hits {
                            if hit.object_id == candidate.object.id {
                                continue;
                            }
                            if let Some(&ref_idx) = ref_by_id.get(&hit.object_id)
                                && relation_matches(operator, bbox, hit.bbox)
                            {
                                let distance = rect_distance(bbox, hit.bbox);
                                per_ref
                                    .entry(ref_idx)
                                    .and_modify(|existing| {
                                        if distance < *existing {
                                            *existing = distance;
                                        }
                                    })
                                    .or_insert(distance);
                            }
                        }
                    }
                    if let Some(page_unindexed) = unindexed_refs_by_page.get(&page) {
                        for &ref_idx in page_unindexed {
                            let (reference, ref_geoms) = &geometric_references[ref_idx];
                            if reference.object.id == candidate.object.id {
                                continue;
                            }
                            for &(ref_page, ref_bbox) in ref_geoms {
                                if ref_page == page && relation_matches(operator, bbox, ref_bbox) {
                                    let distance = rect_distance(bbox, ref_bbox);
                                    per_ref
                                        .entry(ref_idx)
                                        .and_modify(|existing| {
                                            if distance < *existing {
                                                *existing = distance;
                                            }
                                        })
                                        .or_insert(distance);
                                }
                            }
                        }
                    }
                }
                let count = per_ref.len();
                let best = per_ref
                    .into_iter()
                    .map(|(ref_idx, distance)| (geometric_references[ref_idx].0, distance))
                    .min_by(|(left, left_d), (right, right_d)| {
                        left_d
                            .total_cmp(right_d)
                            .then_with(|| canonical_candidate_cmp(left, right))
                    });
                (count, best)
            };
            if let Some((reference, distance_pt)) = best {
                out.push(QueryMatch {
                    object: candidate.object.clone(),
                    relation: Some(SpatialRelation {
                        kind: relation_kind(operator),
                        anchor: reference.object.id,
                        distance_pt: round_points(distance_pt),
                        matching_anchor_count,
                    }),
                });
            }
        }
        return Ok(out);
    }

    Ok(selected
        .iter()
        .filter_map(|candidate| {
            let geometries = candidate.geometries(pages);
            if geometries.is_empty() {
                unavailable.insert(candidate.object.id.to_string());
                return None;
            }
            let mut applicable = geometric_references
                .iter()
                .filter_map(|(reference, reference_geometries)| {
                    if candidate.object.id == reference.object.id {
                        return None;
                    }
                    let distance = geometries
                        .iter()
                        .flat_map(|(page, bbox)| {
                            reference_geometries
                                .iter()
                                .filter(move |(reference_page, reference_bbox)| {
                                    page == reference_page
                                        && relation_matches(operator, *bbox, *reference_bbox)
                                })
                                .map(move |(_, reference_bbox)| {
                                    rect_distance(*bbox, *reference_bbox)
                                })
                        })
                        .min_by(f64::total_cmp)?;
                    Some((reference, distance))
                })
                .collect::<Vec<_>>();
            applicable.sort_by(|(left, left_distance), (right, right_distance)| {
                left_distance
                    .total_cmp(right_distance)
                    .then_with(|| canonical_candidate_cmp(left, right))
            });
            let matching_anchor_count = applicable.len();
            let (reference, distance_pt) = applicable.into_iter().next()?;
            Some(QueryMatch {
                object: candidate.object.clone(),
                relation: Some(SpatialRelation {
                    kind: relation_kind(operator),
                    anchor: reference.object.id,
                    distance_pt: round_points(distance_pt),
                    matching_anchor_count,
                }),
            })
        })
        .collect())
}

fn execute_distance_to_filtered(
    selected: &[Candidate],
    reference: &Candidate,
    pages: Option<PageRange>,
    comparison: DistanceComparison,
    limit_pt: f32,
    unavailable: &mut BTreeSet<String>,
) -> Result<Vec<QueryMatch>, DocsightError> {
    let reference_geometries = reference.geometries(None);
    if reference_geometries.is_empty() {
        return Err(DocsightError::UnsupportedFeature {
            feature: format!(
                "spatial query target {} has no canonical page-point geometry",
                reference.object.id
            ),
        });
    }

    Ok(selected
        .iter()
        .filter_map(|candidate| {
            if candidate.object.id == reference.object.id {
                return None;
            }
            let geometries = candidate.geometries(pages);
            if geometries.is_empty() {
                unavailable.insert(candidate.object.id.to_string());
                return None;
            }
            let distance_pt = geometries
                .iter()
                .flat_map(|(page, bbox)| {
                    reference_geometries
                        .iter()
                        .filter(move |(reference_page, _)| page == reference_page)
                        .map(move |(_, reference_bbox)| rect_distance(*bbox, *reference_bbox))
                })
                .min_by(f64::total_cmp)?;
            let matches = match comparison {
                DistanceComparison::LessThan => distance_pt < f64::from(limit_pt),
                DistanceComparison::LessThanOrEqual => distance_pt <= f64::from(limit_pt),
            };
            matches.then(|| QueryMatch {
                object: candidate.object.clone(),
                relation: Some(SpatialRelation {
                    kind: QueryRelation::DistanceTo,
                    anchor: reference.object.id,
                    distance_pt: round_points(distance_pt),
                    matching_anchor_count: 1,
                }),
            })
        })
        .collect())
}

fn spatial_query_rect(
    spatial_index: &SpatialIndexSource<'_>,
    page: u32,
    bbox: Rect,
    operator: SpatialOperator,
) -> Result<Option<Rect>, DocsightError> {
    let Some(bounds) = spatial_index.page_bounds(page)? else {
        return Ok(None);
    };
    let rect = match operator {
        SpatialOperator::Above => {
            let y1 = bounds.y1;
            if bbox.y1 <= y1 && bbox.x0 <= bbox.x1 {
                Some(Rect {
                    x0: bbox.x0,
                    y0: bbox.y1,
                    x1: bbox.x1,
                    y1,
                })
            } else {
                None
            }
        }
        SpatialOperator::Below => {
            let y0 = bounds.y0;
            if y0 <= bbox.y0 && bbox.x0 <= bbox.x1 {
                Some(Rect {
                    x0: bbox.x0,
                    y0,
                    x1: bbox.x1,
                    y1: bbox.y0,
                })
            } else {
                None
            }
        }
        SpatialOperator::Inside => {
            if bbox.x0 <= bbox.x1 && bbox.y0 <= bbox.y1 {
                Some(bbox)
            } else {
                None
            }
        }
        SpatialOperator::Overlaps => {
            if bbox.x0 < bbox.x1 && bbox.y0 < bbox.y1 {
                Some(bbox)
            } else {
                None
            }
        }
        SpatialOperator::Nearest => None,
    };
    Ok(rect)
}

fn relation_matches(operator: SpatialOperator, object: Rect, anchor: Rect) -> bool {
    match operator {
        SpatialOperator::Above => {
            object.y1 <= anchor.y0 && intervals_overlap(object.x0, object.x1, anchor.x0, anchor.x1)
        }
        SpatialOperator::Below => {
            object.y0 >= anchor.y1 && intervals_overlap(object.x0, object.x1, anchor.x0, anchor.x1)
        }
        SpatialOperator::Inside => {
            object.x0 >= anchor.x0
                && object.y0 >= anchor.y0
                && object.x1 <= anchor.x1
                && object.y1 <= anchor.y1
        }
        SpatialOperator::Overlaps => object.intersects(anchor),
        SpatialOperator::Nearest => true,
    }
}

fn relation_kind(operator: SpatialOperator) -> QueryRelation {
    match operator {
        SpatialOperator::Above => QueryRelation::Above,
        SpatialOperator::Below => QueryRelation::Below,
        SpatialOperator::Inside => QueryRelation::Inside,
        SpatialOperator::Overlaps => QueryRelation::Overlaps,
        SpatialOperator::Nearest => QueryRelation::Nearest,
    }
}

fn intervals_overlap(left_start: f32, left_end: f32, right_start: f32, right_end: f32) -> bool {
    left_start < right_end && right_start < left_end
}

fn rect_distance(left: Rect, right: Rect) -> f64 {
    let dx = if left.x1 < right.x0 {
        f64::from(right.x0 - left.x1)
    } else if right.x1 < left.x0 {
        f64::from(left.x0 - right.x1)
    } else {
        0.0
    };
    let dy = if left.y1 < right.y0 {
        f64::from(right.y0 - left.y1)
    } else if right.y1 < left.y0 {
        f64::from(left.y0 - right.y1)
    } else {
        0.0
    };
    dx.hypot(dy)
}

fn round_points(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

#[derive(Clone, Copy)]
struct SelectorSubject<'a> {
    kind: SemanticKind,
    style_id: Option<&'a str>,
    heading_level: Option<u8>,
    alt_text: Option<&'a str>,
    is_caption: bool,
    cell_row: Option<u32>,
    cell_col: Option<u32>,
}

impl SelectorSubject<'_> {
    fn from_kind(kind: SemanticKind) -> Self {
        Self {
            kind,
            style_id: None,
            heading_level: None,
            alt_text: None,
            is_caption: false,
            cell_row: None,
            cell_col: None,
        }
    }
}

fn selector_parts_match(subject: SelectorSubject<'_>, selector: &Selector) -> bool {
    let kind_ok = match selector.kind {
        SelectorKind::Object => true,
        SelectorKind::Paragraph => subject.kind == SemanticKind::Paragraph,
        SelectorKind::Heading => subject.kind == SemanticKind::Heading,
        SelectorKind::ListItem => subject.kind == SemanticKind::ListItem,
        SelectorKind::Table => subject.kind == SemanticKind::Table,
        SelectorKind::Figure => subject.kind == SemanticKind::Figure,
        SelectorKind::Shape => subject.kind == SemanticKind::Shape,
        SelectorKind::Note => subject.kind == SemanticKind::Note,
        SelectorKind::Unknown => subject.kind == SemanticKind::Unknown,
        SelectorKind::Header => subject.kind == SemanticKind::Header,
        SelectorKind::Footer => subject.kind == SemanticKind::Footer,
        SelectorKind::Watermark => subject.kind == SemanticKind::Watermark,
        SelectorKind::CommentMarker => subject.kind == SemanticKind::CommentMarker,
        SelectorKind::Annotation => subject.kind == SemanticKind::Annotation,
        SelectorKind::Caption => subject.is_caption,
        SelectorKind::TableCell => subject.kind == SemanticKind::TableCell,
        SelectorKind::Hyperlink => subject.kind == SemanticKind::Hyperlink,
    };
    if !kind_ok {
        return false;
    }
    for filter in &selector.filters {
        let matched = match filter {
            SelectorFilter::HeadingLevelAtMost(level) => {
                subject.heading_level.is_some_and(|value| value <= *level)
            }
            SelectorFilter::ConfidenceGreaterThan(_) => true,
            SelectorFilter::AltEquals(value) => subject.alt_text == Some(value.as_str()),
            SelectorFilter::StyleEquals(value) => subject.style_id == Some(value.as_str()),
            SelectorFilter::Row(comparison, expected) => subject
                .cell_row
                .is_some_and(|actual| comparison.matches(actual, *expected)),
            SelectorFilter::Col(comparison, expected) => subject
                .cell_col
                .is_some_and(|actual| comparison.matches(actual, *expected)),
        };
        if !matched {
            return false;
        }
    }
    true
}

fn selector_kind_matches(candidate: &Candidate, kind: SelectorKind) -> bool {
    selector_parts_match(
        SelectorSubject {
            kind: candidate.object.kind,
            style_id: candidate.style_id.as_deref(),
            heading_level: candidate.heading_level,
            alt_text: candidate.alt_text.as_deref(),
            is_caption: candidate.is_caption,
            cell_row: candidate.cell_row,
            cell_col: candidate.cell_col,
        },
        &Selector {
            kind,
            filters: Vec::new(),
            contains: Vec::new(),
            matches: Vec::new(),
        },
    )
}

fn block_occupies_range(block: &Block, pages: PageRange) -> bool {
    block.page.is_some_and(|page| pages.contains(page))
        || block
            .continuations
            .iter()
            .any(|continuation| pages.contains(continuation.page))
}

fn block_meta(block: &Block) -> (Option<u8>, Option<&str>, Option<&str>, Option<&str>) {
    match &block.content {
        BlockContent::Paragraph(value) => (None, value.style_id.as_deref(), None, None),
        BlockContent::Heading(value) => (Some(value.level), value.style_id.as_deref(), None, None),
        BlockContent::ListItem(value) => (None, value.style_id.as_deref(), None, None),
        BlockContent::Table(_) => (None, None, None, None),
        BlockContent::Figure(value) => (None, None, value.alt_text.as_deref(), None),
        BlockContent::Shape(_) | BlockContent::Unknown(_) => (None, None, None, None),
        BlockContent::Note(value) => (None, None, None, value.anchor_path.as_deref()),
    }
}

fn text_matches_predicates(primary: &str, secondary: Option<&str>, selector: &Selector) -> bool {
    for needle in &selector.contains {
        let found =
            primary.contains(needle) || secondary.is_some_and(|target| target.contains(needle));
        if !found {
            return false;
        }
    }
    for compiled in &selector.matches {
        let found = compiled.regex.is_match(primary)
            || secondary.is_some_and(|target| compiled.regex.is_match(target));
        if !found {
            return false;
        }
    }
    true
}

fn block_matches_selector(block: &Block, is_caption: bool, selector: &Selector) -> bool {
    let (heading_level, style_id, alt_text, _) = block_meta(block);
    let subject = SelectorSubject {
        kind: block.kind.into(),
        style_id,
        heading_level,
        alt_text,
        is_caption,
        cell_row: None,
        cell_col: None,
    };
    if !selector_parts_match(subject, selector) {
        return false;
    }
    if selector.filters.iter().any(|filter| match filter {
        SelectorFilter::ConfidenceGreaterThan(value) => block.confidence <= *value,
        _ => false,
    }) {
        return false;
    }
    if selector.contains.is_empty() && selector.matches.is_empty() {
        return true;
    }
    let mut cached_text: Option<String> = None;
    for needle in &selector.contains {
        let mut found = false;
        block.visit_text(|chunk| {
            if chunk.contains(needle) {
                found = true;
            }
        });
        if !found {
            let full = cached_text.get_or_insert_with(|| block.text());
            if !full.contains(needle) {
                return false;
            }
        }
    }
    if !selector.matches.is_empty() {
        let full = cached_text.get_or_insert_with(|| block.text());
        for compiled in &selector.matches {
            if !compiled.regex.is_match(full) {
                return false;
            }
        }
    }
    true
}

fn overlay_matches_selector(overlay: &Overlay, selector: &Selector) -> bool {
    if !selector_parts_match(SelectorSubject::from_kind(overlay.kind.into()), selector) {
        return false;
    }
    if selector.filters.iter().any(|filter| match filter {
        SelectorFilter::ConfidenceGreaterThan(value) => 1.0 <= *value,
        _ => false,
    }) {
        return false;
    }
    text_matches_predicates(&overlay.text, None, selector)
}

fn table_cell_matches_selector(table: &Block, cell: &TableCell, selector: &Selector) -> bool {
    let subject = SelectorSubject {
        cell_row: Some(cell.row),
        cell_col: Some(cell.column),
        ..SelectorSubject::from_kind(SemanticKind::TableCell)
    };
    if !selector_parts_match(subject, selector) {
        return false;
    }
    if selector.filters.iter().any(|filter| match filter {
        SelectorFilter::ConfidenceGreaterThan(value) => table.confidence <= *value,
        _ => false,
    }) {
        return false;
    }
    text_matches_predicates(&cell.text, None, selector)
}

fn hyperlink_matches_selector(link: &Hyperlink, selector: &Selector) -> bool {
    if !selector_parts_match(
        SelectorSubject::from_kind(SemanticKind::Hyperlink),
        selector,
    ) {
        return false;
    }
    if selector.filters.iter().any(|filter| match filter {
        SelectorFilter::ConfidenceGreaterThan(value) => 1.0 <= *value,
        _ => false,
    }) {
        return false;
    }
    text_matches_predicates(&link.text, Some(&link.target), selector)
}

fn candidate_matches_selector(candidate: &Candidate, selector: &Selector) -> bool {
    let subject = SelectorSubject {
        kind: candidate.object.kind,
        style_id: candidate.style_id.as_deref(),
        heading_level: candidate.heading_level,
        alt_text: candidate.alt_text.as_deref(),
        is_caption: candidate.is_caption,
        cell_row: candidate.cell_row,
        cell_col: candidate.cell_col,
    };
    if !selector_parts_match(subject, selector) {
        return false;
    }
    if selector.filters.iter().any(|filter| match filter {
        SelectorFilter::ConfidenceGreaterThan(value) => candidate.object.confidence <= *value,
        _ => false,
    }) {
        return false;
    }
    text_matches_predicates(
        &candidate.search_text,
        candidate.link_target.as_deref(),
        selector,
    )
}

fn candidate_from_block_with_caption(block: &Block, is_caption: bool) -> Candidate {
    let (heading_level, style_id, alt_text, note_anchor_path) = block_meta(block);
    let search_text = block.text();
    let (text_snippet, text_truncated) = semantic_snippet(&search_text);
    Candidate {
        object: SemanticObject {
            id: block.id,
            kind: block.kind.into(),
            page: block.page,
            bbox: block.bbox,
            z_index: block.z_index,
            reading_order: block.reading_order,
            source: block.source.path.clone(),
            confidence: block.confidence,
            text_snippet,
            text_truncated,
            continuations: block.continuations.clone(),
        },
        search_text,
        heading_level,
        style_id: style_id.map(str::to_owned),
        alt_text: alt_text.map(str::to_owned),
        note_anchor_path: note_anchor_path.map(str::to_owned),
        is_caption,
        cell_row: None,
        cell_col: None,
        link_target: None,
    }
}

fn candidate_from_overlay(overlay: &Overlay, reading_order: u32) -> Candidate {
    let (text_snippet, text_truncated) = semantic_snippet(&overlay.text);
    Candidate {
        object: SemanticObject {
            id: overlay.id,
            kind: overlay.kind.into(),
            page: Some(overlay.page),
            bbox: overlay.bbox,
            z_index: 1,
            reading_order,
            source: overlay.source.path.clone(),
            confidence: overlay.confidence.unwrap_or(1.0),
            text_snippet,
            text_truncated,
            continuations: Vec::new(),
        },
        search_text: overlay.text.clone(),
        heading_level: None,
        style_id: None,
        alt_text: None,
        note_anchor_path: None,
        is_caption: false,
        cell_row: None,
        cell_col: None,
        link_target: None,
    }
}

fn candidate_from_table_cell(table: &Block, cell: &TableCell) -> Candidate {
    let (text_snippet, text_truncated) = semantic_snippet(&cell.text);
    Candidate {
        object: SemanticObject {
            id: cell.id,
            kind: SemanticKind::TableCell,
            page: cell.page.or(table.page),
            bbox: cell.bbox,
            z_index: table.z_index,
            reading_order: table.reading_order,
            source: cell.source.path.clone(),
            confidence: table.confidence,
            text_snippet,
            text_truncated,
            continuations: cell.continuations.clone(),
        },
        search_text: cell.text.clone(),
        heading_level: None,
        style_id: None,
        alt_text: None,
        note_anchor_path: None,
        is_caption: false,
        cell_row: Some(cell.row),
        cell_col: Some(cell.column),
        link_target: None,
    }
}

fn candidate_from_hyperlink(link: &Hyperlink, reading_order: u32) -> Candidate {
    let (text_snippet, text_truncated) = semantic_snippet(&link.text);
    Candidate {
        object: SemanticObject {
            id: link.id,
            kind: SemanticKind::Hyperlink,
            page: link.page,
            bbox: link.bbox,
            z_index: 1,
            reading_order,
            source: link.source.path.clone(),
            confidence: 1.0,
            text_snippet,
            text_truncated,
            continuations: Vec::new(),
        },
        search_text: link.text.clone(),
        heading_level: None,
        style_id: None,
        alt_text: None,
        note_anchor_path: None,
        is_caption: false,
        cell_row: None,
        cell_col: None,
        link_target: Some(link.target.clone()),
    }
}

fn semantic_snippet(text: &str) -> (String, bool) {
    const MAX_CHARS: usize = 240;
    if text.chars().count() <= MAX_CHARS {
        return (text.to_owned(), false);
    }
    (text.chars().take(MAX_CHARS).collect(), true)
}

fn canonical_candidate_cmp(left: &Candidate, right: &Candidate) -> Ordering {
    left.object
        .page
        .unwrap_or(u32::MAX)
        .cmp(&right.object.page.unwrap_or(u32::MAX))
        .then_with(|| left.object.reading_order.cmp(&right.object.reading_order))
        .then_with(|| left.object.id.cmp(&right.object.id))
}

fn query_match_cmp(left: &QueryMatch, right: &QueryMatch) -> Ordering {
    left.object
        .page
        .unwrap_or(u32::MAX)
        .cmp(&right.object.page.unwrap_or(u32::MAX))
        .then_with(|| left.object.reading_order.cmp(&right.object.reading_order))
        .then_with(|| left.object.id.cmp(&right.object.id))
}

fn parse_query(input: &str) -> Result<QueryNode, DocsightError> {
    let mut rest = input.trim();
    if rest.is_empty() {
        return invalid_query("query must not be empty");
    }
    let outer_pages = if let Some((pages, next)) = try_parse_page_scope(rest)? {
        rest = next;
        Some(pages)
    } else {
        None
    };
    let (expr, trailing) = parse_or_expr(rest, 0, outer_pages.is_some())?;
    if !trailing.trim().is_empty() {
        return invalid_query("unexpected trailing input");
    }
    Ok(match outer_pages {
        Some(pages) => QueryNode::Scoped {
            pages,
            expr: Box::new(expr),
        },
        None => expr,
    })
}

fn parse_or_expr(
    input: &str,
    depth: usize,
    outer_scoped: bool,
) -> Result<(QueryNode, &str), DocsightError> {
    let (mut left, mut rest) = parse_and_expr(input, depth, outer_scoped)?;
    while let Some(after_kw) = strip_keyword(rest.trim_start(), "OR") {
        let (right, next) = parse_and_expr(after_kw, depth, outer_scoped)?;
        left = QueryNode::Or(Box::new(left), Box::new(right));
        rest = next;
    }
    Ok((left, rest))
}

fn parse_and_expr(
    input: &str,
    depth: usize,
    outer_scoped: bool,
) -> Result<(QueryNode, &str), DocsightError> {
    let (mut left, mut rest) = parse_not_expr(input, depth, outer_scoped)?;
    while let Some(after_kw) = strip_keyword(rest.trim_start(), "AND") {
        let (right, next) = parse_not_expr(after_kw, depth, outer_scoped)?;
        left = QueryNode::And(Box::new(left), Box::new(right));
        rest = next;
    }
    Ok((left, rest))
}

fn parse_not_expr(
    input: &str,
    depth: usize,
    outer_scoped: bool,
) -> Result<(QueryNode, &str), DocsightError> {
    let trimmed = input.trim_start();
    if let Some(after_kw) = strip_keyword(trimmed, "NOT") {
        let next_depth = next_dql_depth(depth)?;
        let (inner, rest) = parse_not_expr(after_kw, next_depth, outer_scoped)?;
        return Ok((QueryNode::Not(Box::new(inner)), rest));
    }
    parse_primary_expr(trimmed, depth, outer_scoped)
}

fn parse_primary_expr(
    input: &str,
    depth: usize,
    outer_scoped: bool,
) -> Result<(QueryNode, &str), DocsightError> {
    let trimmed = input.trim_start();
    if let Some(after_open) = trimmed.strip_prefix('(') {
        let next_depth = next_dql_depth(depth)?;
        let (inner, after_inner) = parse_or_expr(after_open, next_depth, false)?;
        let Some(after_close) = after_inner.trim_start().strip_prefix(')') else {
            return invalid_query("missing closing ')'");
        };
        return Ok((inner, after_close));
    }
    if let Some((pages, after_scope)) = try_parse_page_scope(trimmed)? {
        if outer_scoped && depth == 0 {
            return invalid_query("ambiguous page scope; wrap individual branches in parentheses");
        }
        let (expr, rest) = if after_scope.starts_with('(') {
            parse_primary_expr(after_scope, depth, false)?
        } else {
            parse_atom_expr(after_scope)?
        };
        return Ok((
            QueryNode::Scoped {
                pages,
                expr: Box::new(expr),
            },
            rest,
        ));
    }
    parse_atom_expr(trimmed)
}

fn parse_atom_expr(input: &str) -> Result<(QueryNode, &str), DocsightError> {
    let (selector, rest) = parse_selector(input)?;
    let rest = rest.trim_start();
    if let Some(after_dist) = rest.strip_prefix("distance-to(") {
        let (reference_id, after_ref) = parse_until_close_paren(after_dist)?;
        validate_object_id(reference_id)?;
        let after_ref = after_ref.trim_start();
        let (comparison, after_cmp) = if let Some(next) = after_ref.strip_prefix("<=") {
            (DistanceComparison::LessThanOrEqual, next)
        } else if let Some(next) = after_ref.strip_prefix('<') {
            (DistanceComparison::LessThan, next)
        } else {
            return invalid_query("distance-to requires '<' or '<=' followed by a point distance");
        };
        let (distance_pt, trailing) = parse_points_prefix(after_cmp.trim_start())?;
        return Ok((
            QueryNode::DistanceTo {
                selector,
                reference_id: reference_id.to_owned(),
                comparison,
                distance_pt,
            },
            trailing,
        ));
    }
    if let Some((operator, after_op)) = try_parse_operator(rest) {
        let (reference_input, trailing) = parse_until_close_paren(after_op)?;
        let (reference, remaining) = parse_selector(reference_input)?;
        if !remaining.trim().is_empty() {
            return invalid_query("spatial relation reference must contain one selector");
        }
        return Ok((
            QueryNode::Spatial {
                selector,
                operator,
                reference,
            },
            trailing,
        ));
    }
    Ok((QueryNode::Select(selector), rest))
}

fn next_dql_depth(depth: usize) -> Result<usize, DocsightError> {
    let next = depth
        .checked_add(1)
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "DQL nesting depth".to_owned(),
            limit: MAX_DQL_DEPTH as u64,
        })?;
    if next > MAX_DQL_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "DQL nesting depth".to_owned(),
            limit: MAX_DQL_DEPTH as u64,
        });
    }
    Ok(next)
}

fn strip_keyword<'a>(input: &'a str, keyword: &str) -> Option<&'a str> {
    let bytes = input.as_bytes();
    let kw_bytes = keyword.as_bytes();
    if bytes.len() < kw_bytes.len() {
        return None;
    }
    if !bytes[..kw_bytes.len()].eq_ignore_ascii_case(kw_bytes) {
        return None;
    }
    let rest = &input[kw_bytes.len()..];
    if rest
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return None;
    }
    Some(rest)
}

fn try_parse_page_scope(input: &str) -> Result<Option<(PageRange, &str)>, DocsightError> {
    let Some(rest) = input.strip_prefix("page[") else {
        return Ok(None);
    };
    let (value, rest) = parse_until_close_bracket(rest)?;
    if !rest.starts_with(char::is_whitespace) {
        return invalid_query("page scope must be followed by a selector");
    }
    let (start, end) = match value.split_once("..") {
        Some((start, end)) => (start, end),
        None => (value, value),
    };
    let start = start
        .parse::<u32>()
        .map_err(|_| DocsightError::InvalidArgument {
            message: "DQL page scope has an invalid start page".to_owned(),
        })?;
    let end = end
        .parse::<u32>()
        .map_err(|_| DocsightError::InvalidArgument {
            message: "DQL page scope has an invalid end page".to_owned(),
        })?;
    Ok(Some((PageRange::new(start, end)?, rest.trim_start())))
}

fn parse_selector(input: &str) -> Result<(Selector, &str), DocsightError> {
    let input = input.trim_start();
    let identifier_len = input
        .char_indices()
        .take_while(|(_, character)| character.is_ascii_lowercase() || *character == '_')
        .map(|(index, character)| index + character.len_utf8())
        .last()
        .unwrap_or(0);
    if identifier_len == 0 {
        return invalid_query("selector must start with a lowercase object kind");
    }
    let kind = parse_selector_kind(&input[..identifier_len])?;
    let mut rest = &input[identifier_len..];
    let mut filters = Vec::new();
    while let Some(bracketed) = rest.strip_prefix('[') {
        let (filter, next) = parse_until_close_bracket(bracketed)?;
        filters.push(parse_filter(kind, filter)?);
        rest = next;
    }
    let mut contains = Vec::new();
    let mut matches = Vec::new();
    loop {
        let rest_after_space = rest.trim_start();
        if let Some(contains_input) = rest_after_space.strip_prefix("contains(") {
            let (argument, next) = parse_until_close_paren(contains_input)?;
            let text = parse_json_string(argument.trim(), "contains")?;
            contains.push(text);
            rest = next;
        } else if let Some(matches_input) = rest_after_space.strip_prefix("matches(") {
            let (argument, next) = parse_until_close_paren(matches_input)?;
            let pattern = parse_json_string(argument.trim(), "matches")?;
            let regex = compile_dql_regex(&pattern)?;
            matches.push(CompiledRegex { pattern, regex });
            rest = next;
        } else {
            break;
        }
    }
    Ok((
        Selector {
            kind,
            filters,
            contains,
            matches,
        },
        rest,
    ))
}

fn compile_dql_regex(pattern: &str) -> Result<Regex, DocsightError> {
    RegexBuilder::new(pattern)
        .nest_limit(MAX_FIND_REGEX_NEST_LIMIT)
        .size_limit(MAX_FIND_REGEX_BYTES)
        .dfa_size_limit(MAX_FIND_REGEX_BYTES)
        .build()
        .map_err(|error| match error {
            regex::Error::CompiledTooBig(limit) => DocsightError::ResourceLimit {
                resource: "DQL regex compiled size".to_owned(),
                limit: limit as u64,
            },
            regex::Error::Syntax(message)
                if message.contains("exceed the maximum number of nested parentheses/brackets") =>
            {
                DocsightError::ResourceLimit {
                    resource: "DQL regex nesting".to_owned(),
                    limit: u64::from(MAX_FIND_REGEX_NEST_LIMIT),
                }
            }
            other => DocsightError::InvalidArgument {
                message: format!("invalid DQL regex: {other}"),
            },
        })
}

fn parse_selector_kind(input: &str) -> Result<SelectorKind, DocsightError> {
    match input {
        "object" => Ok(SelectorKind::Object),
        "paragraph" => Ok(SelectorKind::Paragraph),
        "heading" => Ok(SelectorKind::Heading),
        "list_item" => Ok(SelectorKind::ListItem),
        "table" => Ok(SelectorKind::Table),
        "figure" => Ok(SelectorKind::Figure),
        "shape" => Ok(SelectorKind::Shape),
        "note" => Ok(SelectorKind::Note),
        "unknown" => Ok(SelectorKind::Unknown),
        "header" => Ok(SelectorKind::Header),
        "footer" => Ok(SelectorKind::Footer),
        "watermark" => Ok(SelectorKind::Watermark),
        "comment_marker" => Ok(SelectorKind::CommentMarker),
        "annotation" => Ok(SelectorKind::Annotation),
        "caption" => Ok(SelectorKind::Caption),
        "table_cell" => Ok(SelectorKind::TableCell),
        "hyperlink" => Ok(SelectorKind::Hyperlink),
        _ => Err(DocsightError::UnsupportedFeature {
            feature: format!("DQL selector '{input}'"),
        }),
    }
}

fn parse_filter(kind: SelectorKind, input: &str) -> Result<SelectorFilter, DocsightError> {
    if let Some(rest) = input.strip_prefix("row")
        && let Some((comparison, value)) = parse_int_comparison(rest, "row filter")?
    {
        if kind != SelectorKind::TableCell {
            return invalid_query("row filter is valid only for table_cell selectors");
        }
        return Ok(SelectorFilter::Row(comparison, value));
    }
    if let Some(rest) = input.strip_prefix("col")
        && let Some((comparison, value)) = parse_int_comparison(rest, "col filter")?
    {
        if kind != SelectorKind::TableCell {
            return invalid_query("col filter is valid only for table_cell selectors");
        }
        return Ok(SelectorFilter::Col(comparison, value));
    }
    if let Some(value) = input.strip_prefix("level<=") {
        if kind != SelectorKind::Heading {
            return invalid_query("level filter is valid only for heading selectors");
        }
        let value = value
            .parse::<u8>()
            .map_err(|_| DocsightError::InvalidArgument {
                message: "heading level filter must contain an integer".to_owned(),
            })?;
        if value == 0 {
            return invalid_query("heading level filter must be at least 1");
        }
        return Ok(SelectorFilter::HeadingLevelAtMost(value));
    }
    if let Some(value) = input.strip_prefix("confidence>") {
        let value = value
            .parse::<f32>()
            .map_err(|_| DocsightError::InvalidArgument {
                message: "confidence filter must contain a finite number".to_owned(),
            })?;
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return invalid_query("confidence filter must be between 0 and 1");
        }
        return Ok(SelectorFilter::ConfidenceGreaterThan(value));
    }
    if let Some(value) = input.strip_prefix("alt=") {
        if kind != SelectorKind::Figure {
            return invalid_query("alt filter is valid only for figure selectors");
        }
        let value = parse_json_string(value, "alt filter")?;
        return Ok(SelectorFilter::AltEquals(value));
    }
    if let Some(value) = input.strip_prefix("style=") {
        if !matches!(
            kind,
            SelectorKind::Paragraph | SelectorKind::Heading | SelectorKind::ListItem
        ) {
            return invalid_query("style filter is valid only for text block selectors");
        }
        let value = parse_json_string(value, "style filter")?;
        return Ok(SelectorFilter::StyleEquals(value));
    }
    invalid_query("unsupported selector filter")
}

fn parse_int_comparison(
    input: &str,
    label: &str,
) -> Result<Option<(IntComparison, u32)>, DocsightError> {
    let (comparison, raw) = if let Some(rest) = input.strip_prefix("<=") {
        (IntComparison::Le, rest)
    } else if let Some(rest) = input.strip_prefix(">=") {
        (IntComparison::Ge, rest)
    } else if let Some(rest) = input.strip_prefix('=') {
        (IntComparison::Eq, rest)
    } else if let Some(rest) = input.strip_prefix('<') {
        (IntComparison::Lt, rest)
    } else if let Some(rest) = input.strip_prefix('>') {
        (IntComparison::Gt, rest)
    } else {
        return Ok(None);
    };
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(DocsightError::InvalidArgument {
            message: format!("{label} must contain a non-negative integer"),
        });
    }
    let value = raw
        .parse::<u32>()
        .map_err(|_| DocsightError::InvalidArgument {
            message: format!("{label} integer is out of range"),
        })?;
    Ok(Some((comparison, value)))
}

fn parse_json_string(input: &str, label: &str) -> Result<String, DocsightError> {
    serde_json::from_str(input).map_err(|_| DocsightError::InvalidArgument {
        message: format!("{label} requires a JSON string literal"),
    })
}

fn try_parse_operator(input: &str) -> Option<(SpatialOperator, &str)> {
    for (name, operator) in [
        ("above(", SpatialOperator::Above),
        ("below(", SpatialOperator::Below),
        ("inside(", SpatialOperator::Inside),
        ("overlaps(", SpatialOperator::Overlaps),
        ("nearest(", SpatialOperator::Nearest),
    ] {
        if let Some(rest) = input.strip_prefix(name) {
            return Some((operator, rest));
        }
    }
    None
}

fn parse_until_close_bracket(input: &str) -> Result<(&str, &str), DocsightError> {
    let mut quote = false;
    let mut escaped = false;
    for (index, character) in input.char_indices() {
        if quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                quote = false;
            }
        } else if character == '"' {
            quote = true;
        } else if character == ']' {
            return Ok((&input[..index], &input[index + 1..]));
        }
    }
    invalid_query("selector filter is missing a closing ']'")
}

fn parse_until_close_paren(input: &str) -> Result<(&str, &str), DocsightError> {
    let mut quote = false;
    let mut escaped = false;
    let mut depth = 0_usize;
    for (index, character) in input.char_indices() {
        if quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                quote = false;
            }
        } else if character == '"' {
            quote = true;
        } else if character == '(' {
            depth = depth
                .checked_add(1)
                .ok_or_else(|| DocsightError::ResourceLimit {
                    resource: "DQL parenthesis nesting".to_owned(),
                    limit: MAX_DQL_DEPTH as u64,
                })?;
            if depth > MAX_DQL_DEPTH {
                return Err(DocsightError::ResourceLimit {
                    resource: "DQL parenthesis nesting".to_owned(),
                    limit: MAX_DQL_DEPTH as u64,
                });
            }
        } else if character == ')' {
            if depth == 0 {
                return Ok((&input[..index], &input[index + 1..]));
            }
            depth -= 1;
        }
    }
    invalid_query("spatial relation is missing a closing ')'")
}

fn parse_points_prefix(input: &str) -> Result<(f32, &str), DocsightError> {
    let token_len = input
        .char_indices()
        .take_while(|(_, ch)| !ch.is_whitespace() && *ch != ')')
        .map(|(idx, ch)| idx + ch.len_utf8())
        .last()
        .unwrap_or(0);
    let token = &input[..token_len];
    let rest = &input[token_len..];
    let Some(value) = token.strip_suffix("pt") else {
        return invalid_query("spatial distances must use the 'pt' unit");
    };
    let value = value.trim();
    let points = value
        .parse::<f32>()
        .map_err(|_| DocsightError::InvalidArgument {
            message: "spatial distance must be a finite positive number".to_owned(),
        })?;
    if !points.is_finite() || points <= 0.0 {
        return invalid_query("spatial distance must be a finite positive number");
    }
    Ok((points, rest))
}

fn validate_object_id(value: &str) -> Result<(), DocsightError> {
    if value.is_empty()
        || !value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return invalid_query("distance-to requires a canonical object ID");
    }
    Ok(())
}

fn invalid_query<T>(message: &str) -> Result<T, DocsightError> {
    Err(DocsightError::InvalidArgument {
        message: format!("invalid DQL: {message}"),
    })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverviewCounts {
    pub blocks: usize,
    pub headings: usize,
    pub tables: usize,
    pub figures: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverviewResult {
    pub format: DocumentFormat,
    pub page_count: usize,
    pub counts: OverviewCounts,
    pub total_landmarks: usize,
    pub landmarks: Vec<SemanticObject>,
}

pub fn overview(document: &Document) -> Result<OverviewResult, DocsightError> {
    let mut index = CandidateIndex::new(document, None);
    let landmarks = index
        .collect_matching_candidates(None, |kind, _, _, _, _| {
            matches!(
                kind,
                SemanticKind::Heading | SemanticKind::Table | SemanticKind::Figure
            )
        })?
        .into_iter()
        .map(|candidate| candidate.object)
        .collect::<Vec<_>>();
    let total_landmarks = landmarks.len();
    Ok(OverviewResult {
        format: document.format,
        page_count: document.pages.len(),
        counts: OverviewCounts {
            blocks: document.blocks.len(),
            headings: document.headings().count(),
            tables: document.tables().count(),
            figures: document.figures().count(),
        },
        total_landmarks,
        landmarks,
    })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ViewportTarget {
    Object { id: ObjectId },
    PageRange { start_page: u32, end_page: u32 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewportRole {
    Target,
    PageRange,
    ParentHeading,
    Previous,
    Next,
    RelatedCaption,
    RelatedNote,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ViewportRelationship {
    pub role: ViewportRole,
    pub confidence: f32,
    pub provenance: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ViewportObject {
    pub object: SemanticObject,
    pub relationships: Vec<ViewportRelationship>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VisualReference {
    pub page: u32,
    pub bbox: Rect,
    pub dpi: u16,
    pub command: String,
    pub artifact_available: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticViewport {
    pub target: ViewportTarget,
    pub scope_pages: Vec<u32>,
    pub total_objects: usize,
    pub objects: Vec<ViewportObject>,
    pub visual_references: Vec<VisualReference>,
}

pub fn focus_object(
    document: &Document,
    object_id: &str,
    include_related: bool,
) -> Result<SemanticViewport, DocsightError> {
    let mut index = CandidateIndex::new(document, None);
    let _ = index.validate_object_count()?;
    let target =
        index
            .find_primary_by_id(object_id)?
            .ok_or_else(|| DocsightError::ObjectNotFound {
                object: object_id.to_owned(),
            })?;
    let (target_page, target_bbox) =
        target
            .geometry()
            .ok_or_else(|| DocsightError::UnsupportedFeature {
                feature: format!(
                    "semantic viewport target {object_id} has no canonical page-point geometry"
                ),
            })?;
    let mut selected = BTreeMap::new();
    add_viewport_entry(
        &mut selected,
        &target,
        ViewportRelationship {
            role: ViewportRole::Target,
            confidence: 1.0,
            provenance: "explicit_object_id".to_owned(),
        },
    );
    if let Some(parent) = index.find_parent_heading(&target) {
        add_viewport_entry(
            &mut selected,
            &parent,
            ViewportRelationship {
                role: ViewportRole::ParentHeading,
                confidence: 0.75,
                provenance: "heading_level_and_reading_order".to_owned(),
            },
        );
    }
    let page_candidates = index.candidates_on_pages(PageRange::new(target_page, target_page)?)?;
    if let Some(position) = page_candidates
        .iter()
        .position(|candidate| candidate.object.id == target.object.id)
    {
        if let Some(previous) = position
            .checked_sub(1)
            .and_then(|index| page_candidates.get(index))
        {
            add_viewport_entry(
                &mut selected,
                previous,
                ViewportRelationship {
                    role: ViewportRole::Previous,
                    confidence: 1.0,
                    provenance: "canonical_reading_order".to_owned(),
                },
            );
        }
        if let Some(next) = page_candidates.get(position + 1) {
            add_viewport_entry(
                &mut selected,
                next,
                ViewportRelationship {
                    role: ViewportRole::Next,
                    confidence: 1.0,
                    provenance: "canonical_reading_order".to_owned(),
                },
            );
        }
    }
    if include_related {
        if !index.document.structure_tree.is_empty() {
            let _ = index.ensure_caption_info()?;
        }
        let page_candidates =
            index.candidates_on_pages(PageRange::new(target_page, target_page)?)?;
        let refs: Vec<&Candidate> = page_candidates.iter().collect();
        if let Some(caption) = nearest_caption(&refs, &target, target_page, target_bbox) {
            add_viewport_entry(
                &mut selected,
                caption,
                ViewportRelationship {
                    role: ViewportRole::RelatedCaption,
                    confidence: 0.5,
                    provenance: "same_page_nearest_caption_geometry".to_owned(),
                },
            );
        }
        for note in page_candidates.iter().filter(|candidate| {
            candidate.object.kind == SemanticKind::Note
                && candidate.note_anchor_path.as_deref() == Some(target.object.source.as_str())
        }) {
            add_viewport_entry(
                &mut selected,
                note,
                ViewportRelationship {
                    role: ViewportRole::RelatedNote,
                    confidence: 1.0,
                    provenance: "source_anchor_path".to_owned(),
                },
            );
        }
    }
    let mut objects = selected.into_values().collect::<Vec<_>>();
    objects.sort_by(|left, right| {
        left.object
            .page
            .unwrap_or(u32::MAX)
            .cmp(&right.object.page.unwrap_or(u32::MAX))
            .then_with(|| left.object.reading_order.cmp(&right.object.reading_order))
            .then_with(|| left.object.id.cmp(&right.object.id))
    });
    let total_objects = objects.len();
    Ok(SemanticViewport {
        target: ViewportTarget::Object {
            id: target.object.id,
        },
        scope_pages: vec![target_page],
        total_objects,
        objects,
        visual_references: vec![visual_reference(target_page, target_bbox)],
    })
}

fn canonical_block_key(block: &Block) -> (u32, u32, ObjectId) {
    (
        block.page.unwrap_or(u32::MAX),
        block.reading_order,
        block.id,
    )
}

struct BoundaryNeighbors {
    parent_heading: Option<Candidate>,
    previous: Option<Candidate>,
    next: Option<Candidate>,
}

pub fn focus_pages(
    document: &Document,
    pages: PageRange,
) -> Result<SemanticViewport, DocsightError> {
    let scope_pages = document
        .pages
        .iter()
        .filter(|page| pages.contains(page.number))
        .map(|page| page.number)
        .collect::<Vec<_>>();
    if scope_pages.is_empty() {
        return Err(DocsightError::ObjectNotFound {
            object: format!("page range {}..{}", pages.start, pages.end),
        });
    }
    let mut index = CandidateIndex::new(document, None);
    let page_candidates = index.candidates_on_pages(pages)?;
    let mut selected = BTreeMap::new();
    for candidate in &page_candidates {
        add_viewport_entry(
            &mut selected,
            candidate,
            ViewportRelationship {
                role: ViewportRole::PageRange,
                confidence: 1.0,
                provenance: "explicit_page_range".to_owned(),
            },
        );
    }
    if let (Some(first), Some(last)) = (page_candidates.first(), page_candidates.last()) {
        let first_key = (
            first.object.page.unwrap_or(u32::MAX),
            first.object.reading_order,
            first.object.id,
        );
        let last_key = (
            last.object.page.unwrap_or(u32::MAX),
            last.object.reading_order,
            last.object.id,
        );
        let BoundaryNeighbors {
            parent_heading: parent,
            previous,
            next,
        } = index.find_boundary_neighbors(first_key, last_key)?;
        if let Some(parent) = parent {
            add_viewport_entry(
                &mut selected,
                &parent,
                ViewportRelationship {
                    role: ViewportRole::ParentHeading,
                    confidence: 0.75,
                    provenance: "heading_reading_order_before_page_range".to_owned(),
                },
            );
        }
        if let Some(previous) = previous {
            add_viewport_entry(
                &mut selected,
                &previous,
                ViewportRelationship {
                    role: ViewportRole::Previous,
                    confidence: 1.0,
                    provenance: "canonical_reading_order".to_owned(),
                },
            );
        }
        if let Some(next) = next {
            add_viewport_entry(
                &mut selected,
                &next,
                ViewportRelationship {
                    role: ViewportRole::Next,
                    confidence: 1.0,
                    provenance: "canonical_reading_order".to_owned(),
                },
            );
        }
    }
    let mut objects = selected.into_values().collect::<Vec<_>>();
    objects.sort_by(|left, right| {
        left.object
            .page
            .unwrap_or(u32::MAX)
            .cmp(&right.object.page.unwrap_or(u32::MAX))
            .then_with(|| left.object.reading_order.cmp(&right.object.reading_order))
            .then_with(|| left.object.id.cmp(&right.object.id))
    });
    let total_objects = objects.len();
    let visual_references = document
        .pages
        .iter()
        .filter(|page| pages.contains(page.number))
        .map(|page| {
            Rect::new(0.0, 0.0, page.width_pt, page.height_pt)
                .map(|bbox| visual_reference(page.number, bbox))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(SemanticViewport {
        target: ViewportTarget::PageRange {
            start_page: pages.start,
            end_page: pages.end,
        },
        scope_pages,
        total_objects,
        objects,
        visual_references,
    })
}

fn add_viewport_entry(
    entries: &mut BTreeMap<String, ViewportObject>,
    candidate: &Candidate,
    relationship: ViewportRelationship,
) {
    entries
        .entry(candidate.object.id.to_string())
        .and_modify(|entry| entry.relationships.push(relationship.clone()))
        .or_insert_with(|| ViewportObject {
            object: candidate.object.clone(),
            relationships: vec![relationship],
        });
}

fn visual_reference(page: u32, bbox: Rect) -> VisualReference {
    VisualReference {
        page,
        bbox,
        dpi: 36,
        command: "crop".to_owned(),
        artifact_available: false,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum PeekTarget {
    Page { page: u32 },
    PageRange { start_page: u32, end_page: u32 },
    Object { id: ObjectId },
    Section { index: u32, id: ObjectId },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PeekResult {
    pub target: PeekTarget,
    pub scope_pages: Vec<u32>,
    pub total_objects: usize,
    pub objects: Vec<ViewportObject>,
}

pub fn peek_object(
    document: &Document,
    object_id: &str,
    include_related: bool,
) -> Result<PeekResult, DocsightError> {
    let viewport = context_neighborhood(document, object_id, include_related)?;
    Ok(PeekResult {
        target: PeekTarget::Object {
            id: ObjectId::from_raw(object_id).map_err(|_| DocsightError::ObjectNotFound {
                object: object_id.to_owned(),
            })?,
        },
        scope_pages: viewport.scope_pages,
        total_objects: viewport.total_objects,
        objects: viewport.objects,
    })
}

pub fn peek_pages(document: &Document, pages: PageRange) -> Result<PeekResult, DocsightError> {
    let viewport = focus_pages(document, pages)?;
    let target = if pages.start == pages.end {
        PeekTarget::Page { page: pages.start }
    } else {
        PeekTarget::PageRange {
            start_page: pages.start,
            end_page: pages.end,
        }
    };
    Ok(PeekResult {
        target,
        scope_pages: viewport.scope_pages,
        total_objects: viewport.total_objects,
        objects: viewport.objects,
    })
}

pub fn peek_section(document: &Document, index: u32) -> Result<PeekResult, DocsightError> {
    if index == 0 {
        return Err(DocsightError::InvalidArgument {
            message: "peek --section uses one-based section indexes".to_owned(),
        });
    }
    if document.format == DocumentFormat::Pdf {
        return Err(DocsightError::UnsupportedFeature {
            feature: "peek section targeting for PDF documents".to_owned(),
        });
    }
    let section = document
        .sections
        .iter()
        .find(|section| section.section_index == index)
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: format!("section {index}"),
        })?;
    if document
        .pages
        .iter()
        .any(|page| page.section_index.is_none())
    {
        return Err(DocsightError::UnsupportedFeature {
            feature: "peek section page mapping for pages without a declared section".to_owned(),
        });
    }
    let pages = document.section_page_numbers(index)?;
    let (Some(first_page), Some(last_page)) = (pages.first().copied(), pages.last().copied())
    else {
        return Err(DocsightError::ObjectNotFound {
            object: format!("section {index} pages"),
        });
    };
    let mut result = peek_pages(document, PageRange::new(first_page, last_page)?)?;
    result.target = PeekTarget::Section {
        index,
        id: section.id,
    };
    Ok(result)
}

pub fn context_neighborhood(
    document: &Document,
    object_id: &str,
    include_related: bool,
) -> Result<SemanticViewport, DocsightError> {
    let mut index = CandidateIndex::new(document, None);
    let _ = index.validate_object_count()?;
    match index.find_primary_by_id(object_id)? {
        Some(target) => candidate_neighborhood_lazy(&mut index, &target, include_related),
        None => resolved_object_neighborhood_lazy(&mut index, object_id, include_related),
    }
}

fn candidate_neighborhood_lazy(
    index: &mut CandidateIndex<'_>,
    target: &Candidate,
    include_related: bool,
) -> Result<SemanticViewport, DocsightError> {
    let mut selected = BTreeMap::new();
    add_viewport_entry(
        &mut selected,
        target,
        ViewportRelationship {
            role: ViewportRole::Target,
            confidence: 1.0,
            provenance: "explicit_object_id".to_owned(),
        },
    );
    if let Some(parent) = index.find_parent_heading(target) {
        add_viewport_entry(
            &mut selected,
            &parent,
            ViewportRelationship {
                role: ViewportRole::ParentHeading,
                confidence: 0.75,
                provenance: "heading_level_and_reading_order".to_owned(),
            },
        );
    }
    if let Some(page) = target.object.page {
        let page_candidates = index.candidates_on_pages(PageRange::new(page, page)?)?;
        let refs: Vec<&Candidate> = page_candidates
            .iter()
            .filter(|candidate| candidate.object.geometry_on_page(page).is_some())
            .collect();
        if let Some(position) = refs
            .iter()
            .position(|candidate| candidate.object.id == target.object.id)
        {
            if let Some(previous) = position.checked_sub(1).and_then(|idx| refs.get(idx)) {
                add_viewport_entry(
                    &mut selected,
                    previous,
                    ViewportRelationship {
                        role: ViewportRole::Previous,
                        confidence: 1.0,
                        provenance: "canonical_reading_order".to_owned(),
                    },
                );
            }
            if let Some(next) = refs.get(position + 1) {
                add_viewport_entry(
                    &mut selected,
                    next,
                    ViewportRelationship {
                        role: ViewportRole::Next,
                        confidence: 1.0,
                        provenance: "canonical_reading_order".to_owned(),
                    },
                );
            }
        }
        if include_related {
            if !index.document.structure_tree.is_empty() {
                let _ = index.ensure_caption_info()?;
            }
            if let Some(target_geometry) = target.geometry()
                && let Some(caption) =
                    nearest_caption(&refs, target, target_geometry.0, target_geometry.1)
            {
                add_viewport_entry(
                    &mut selected,
                    caption,
                    ViewportRelationship {
                        role: ViewportRole::RelatedCaption,
                        confidence: 0.5,
                        provenance: "same_page_nearest_caption_geometry".to_owned(),
                    },
                );
            }
            for note in refs.iter().filter(|candidate| {
                candidate.object.kind == SemanticKind::Note
                    && candidate.note_anchor_path.as_deref() == Some(target.object.source.as_str())
            }) {
                add_viewport_entry(
                    &mut selected,
                    note,
                    ViewportRelationship {
                        role: ViewportRole::RelatedNote,
                        confidence: 1.0,
                        provenance: "source_anchor_path".to_owned(),
                    },
                );
            }
        }
    }
    let mut objects = selected.into_values().collect::<Vec<_>>();
    objects.sort_by(|left, right| {
        left.object
            .page
            .unwrap_or(u32::MAX)
            .cmp(&right.object.page.unwrap_or(u32::MAX))
            .then_with(|| left.object.reading_order.cmp(&right.object.reading_order))
            .then_with(|| left.object.id.cmp(&right.object.id))
    });
    let scope_pages = target.object.page.into_iter().collect::<Vec<_>>();
    let visual_references = target
        .geometry()
        .map(|(page, bbox)| vec![visual_reference(page, bbox)])
        .unwrap_or_default();
    Ok(SemanticViewport {
        target: ViewportTarget::Object {
            id: target.object.id,
        },
        scope_pages,
        total_objects: objects.len(),
        objects,
        visual_references,
    })
}

fn resolved_object_neighborhood_lazy(
    index: &mut CandidateIndex<'_>,
    object_id: &str,
    include_related: bool,
) -> Result<SemanticViewport, DocsightError> {
    let object =
        index
            .document
            .resolve_object(object_id)?
            .ok_or_else(|| DocsightError::ObjectNotFound {
                object: object_id.to_owned(),
            })?;
    let anchor = anchor_block_for_object(index.document, &object)
        .map(|block| index.candidate_from_block(block));
    let target = resolved_semantic_object_lazy(index, &object, anchor.as_ref())?;

    let mut viewport = match &anchor {
        Some(anchor) => candidate_neighborhood_lazy(index, anchor, include_related)?,
        None => SemanticViewport {
            target: ViewportTarget::Object { id: target.id },
            scope_pages: Vec::new(),
            total_objects: 0,
            objects: Vec::new(),
            visual_references: Vec::new(),
        },
    };

    for entry in &mut viewport.objects {
        entry
            .relationships
            .retain(|relationship| relationship.role != ViewportRole::Target);
    }
    viewport
        .objects
        .retain(|entry| !entry.relationships.is_empty());
    viewport.objects.push(ViewportObject {
        object: target.clone(),
        relationships: vec![ViewportRelationship {
            role: ViewportRole::Target,
            confidence: 1.0,
            provenance: "explicit_object_id".to_owned(),
        }],
    });
    viewport.objects.sort_by(|left, right| {
        left.object
            .page
            .unwrap_or(u32::MAX)
            .cmp(&right.object.page.unwrap_or(u32::MAX))
            .then_with(|| left.object.reading_order.cmp(&right.object.reading_order))
            .then_with(|| left.object.id.cmp(&right.object.id))
    });
    viewport.target = ViewportTarget::Object { id: target.id };
    viewport.scope_pages = target.page.into_iter().collect();
    viewport.total_objects = viewport.objects.len();
    viewport.visual_references = match (target.page, target.bbox) {
        (Some(page), Some(bbox)) => vec![visual_reference(page, bbox)],
        _ => Vec::new(),
    };
    Ok(viewport)
}

fn anchor_block_for_object<'a>(
    document: &'a Document,
    object: &DocumentObject<'a>,
) -> Option<&'a Block> {
    if let Some(anchor) = object.anchor_block() {
        return Some(anchor);
    }
    let DocumentObject::Hyperlink(link) = object else {
        return None;
    };
    let anchor_path = link.anchor_path.as_deref()?;
    document
        .blocks
        .iter()
        .find(|block| block.source.path == anchor_path)
}

fn resolved_semantic_object_lazy(
    index: &mut CandidateIndex<'_>,
    object: &DocumentObject<'_>,
    anchor: Option<&Candidate>,
) -> Result<SemanticObject, DocsightError> {
    let (z_index, reading_order) = match anchor {
        Some(anchor) => (anchor.object.z_index, anchor.object.reading_order),
        None => {
            let page = object.page().unwrap_or(0);
            let link_position = index
                .document
                .links
                .iter()
                .filter(|link| link.page == Some(page))
                .position(|link| link.id == *object.id())
                .unwrap_or(0);
            (1, index.link_reading_order(page, link_position)?)
        }
    };
    let text = object.text();
    let (text_snippet, text_truncated) = semantic_snippet(&text);
    Ok(SemanticObject {
        id: *object.id(),
        kind: semantic_kind_of(object),
        page: object
            .page()
            .or_else(|| anchor.and_then(|anchor| anchor.object.page)),
        bbox: object.bbox(),
        z_index,
        reading_order,
        source: object.source().path.clone(),
        confidence: object.confidence(),
        text_snippet,
        text_truncated,
        continuations: object.continuations().to_vec(),
    })
}

fn semantic_kind_of(object: &DocumentObject<'_>) -> SemanticKind {
    match object {
        DocumentObject::Block { block, .. } => block.kind.into(),
        DocumentObject::TableCell { .. } => SemanticKind::TableCell,
        DocumentObject::Overlay(overlay) => overlay.kind.into(),
        DocumentObject::Hyperlink(_) => SemanticKind::Hyperlink,
    }
}

fn nearest_caption<'a>(
    page_candidates: &[&'a Candidate],
    target: &Candidate,
    page: u32,
    target_bbox: Rect,
) -> Option<&'a Candidate> {
    page_candidates
        .iter()
        .copied()
        .filter(|candidate| {
            candidate.object.id != target.object.id
                && selector_kind_matches(candidate, SelectorKind::Caption)
                && candidate.object.geometry_on_page(page).is_some()
        })
        .min_by(|left, right| {
            let left_distance = left
                .object
                .geometry_on_page(page)
                .map(|bbox| rect_distance(target_bbox, bbox))
                .unwrap_or(f64::INFINITY);
            let right_distance = right
                .object
                .geometry_on_page(page)
                .map(|bbox| rect_distance(target_bbox, bbox))
                .unwrap_or(f64::INFINITY);
            left_distance
                .total_cmp(&right_distance)
                .then_with(|| canonical_candidate_cmp(left, right))
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveStatus {
    Resolved,
    LowConfidence,
    Ambiguous,
    NoMatch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveReasonCode {
    ExplicitObjectId,
    DirectText,
    TokenOverlap,
    KindConstraint,
    CaptionText,
    HeadingText,
    PageConstraint,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolveReason {
    pub code: ResolveReasonCode,
    pub score: f64,
    pub weight: f64,
    pub contribution: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TextMatch {
    pub start_char: usize,
    pub end_char: usize,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolveCandidate {
    pub object: SemanticObject,
    pub score: f64,
    pub reasons: Vec<ResolveReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_range: Option<TextMatch>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolveQuery {
    pub text: String,
    pub normalized_text: String,
    pub tokens: Vec<String>,
    pub matching: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<SemanticKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<PageRange>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolveResult {
    pub query: ResolveQuery,
    pub status: ResolveStatus,
    pub total_candidates: usize,
    pub candidates: Vec<ResolveCandidate>,
}

pub fn resolve(
    document: &Document,
    text: &str,
    kind: Option<SemanticKind>,
    pages: Option<PageRange>,
) -> Result<ResolveResult, DocsightError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(DocsightError::InvalidArgument {
            message: "resolve --text must not be empty".to_owned(),
        });
    }
    let normalized_query = normalize_lexical(text);
    if normalized_query.is_empty() {
        return Err(DocsightError::InvalidArgument {
            message: "resolve --text must contain letters or numbers".to_owned(),
        });
    }
    let mut index = CandidateIndex::new(document, None);
    let _ = index.validate_object_count()?;
    let query_projection = QueryLexicalProjection::new(text);
    let filtered_candidates = index.collect_by_kind(pages, kind)?;
    let captions = if filtered_candidates.is_empty() {
        Vec::new()
    } else {
        index.collect_caption_entries()?
    };
    let mut heading_order: Vec<(&Block, (u32, u32, ObjectId))> = document
        .blocks
        .iter()
        .filter(|block| block.kind == BlockKind::Heading)
        .map(|block| (block, canonical_block_key(block)))
        .collect();
    heading_order.sort_by_key(|(_, key)| *key);
    let mut heading_lexical_cache: FxHashMap<ObjectId, LexicalProjection> = FxHashMap::default();
    let mut ranked = filtered_candidates
        .iter()
        .filter_map(|candidate| {
            let candidate_projection = LexicalProjection::new(&candidate.search_text);
            let candidate_geometries = candidate.geometries(None);
            let candidate_key = (
                candidate.object.page.unwrap_or(u32::MAX),
                candidate.object.reading_order,
                candidate.object.id,
            );
            let prev_heading = heading_order
                .partition_point(|(_, key)| *key < candidate_key)
                .checked_sub(1)
                .map(|idx| heading_order[idx].0);
            let heading_score = prev_heading
                .map(|heading| {
                    let h_proj = heading_lexical_cache
                        .entry(heading.id)
                        .or_insert_with(|| LexicalProjection::new(&heading.text()));
                    let score = lexical_relation_projected(&query_projection, h_proj);
                    (score, (score > 0.0).then(|| heading.id.to_string()))
                })
                .unwrap_or((0.0, None));
            let caption_score = if candidate_geometries.is_empty() {
                (0.0, None)
            } else {
                captions
                    .iter()
                    .filter_map(|caption| {
                        if caption.id == candidate.object.id {
                            return None;
                        }
                        let lexical =
                            lexical_relation_projected(&query_projection, &caption.projection);
                        if lexical == 0.0 {
                            return None;
                        }
                        let distance = candidate_geometries
                            .iter()
                            .flat_map(|(page, candidate_bbox)| {
                                caption
                                    .geometries
                                    .iter()
                                    .filter(move |(caption_page, _)| page == caption_page)
                                    .map(move |(_, caption_bbox)| {
                                        rect_distance(*candidate_bbox, *caption_bbox)
                                    })
                            })
                            .min_by(f64::total_cmp);
                        let proximity =
                            distance.map_or(0.5, |distance| 1.0 / (1.0 + distance / 72.0));
                        Some((lexical * proximity, caption.id))
                    })
                    .max_by(|(left_score, left_id), (right_score, right_id)| {
                        left_score
                            .total_cmp(right_score)
                            .then_with(|| right_id.cmp(left_id))
                    })
                    .map(|(score, caption_id)| (score, Some(caption_id.to_string())))
                    .unwrap_or((0.0, None))
            };
            score_candidate_lazy(
                candidate,
                &candidate_projection,
                caption_score,
                heading_score,
                &query_projection,
                kind,
                pages,
            )
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| semantic_object_cmp(&left.object, &right.object))
    });
    let status = match ranked.as_slice() {
        [] => ResolveStatus::NoMatch,
        [first, ..] if first.score < RESOLVE_THRESHOLD => ResolveStatus::LowConfidence,
        [first, second, ..] if first.score - second.score <= RESOLVE_AMBIGUITY_MARGIN => {
            ResolveStatus::Ambiguous
        }
        _ => ResolveStatus::Resolved,
    };
    Ok(ResolveResult {
        query: ResolveQuery {
            text: text.to_owned(),
            tokens: normalized_query
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            normalized_text: normalized_query,
            matching: RESOLVE_MATCHING.to_owned(),
            kind,
            pages,
        },
        status,
        total_candidates: ranked.len(),
        candidates: ranked,
    })
}

#[allow(clippy::too_many_arguments)]
fn score_candidate_lazy(
    candidate: &Candidate,
    candidate_projection: &LexicalProjection,
    (caption_score, caption_evidence): (f64, Option<String>),
    (heading_score, heading_evidence): (f64, Option<String>),
    query_projection: &QueryLexicalProjection,
    kind: Option<SemanticKind>,
    pages: Option<PageRange>,
) -> Option<ResolveCandidate> {
    let contains_normalized = candidate_projection
        .normalized
        .contains(&query_projection.normalized);
    let matched_range = if contains_normalized {
        find_casefold_lazy(&candidate.search_text, query_projection)
            .or_else(|| find_normalized_lazy(&candidate.search_text, query_projection))
    } else {
        None
    };
    let direct_score = if candidate_projection.normalized == query_projection.normalized {
        1.0
    } else if contains_normalized || matched_range.is_some() {
        0.9
    } else {
        0.0
    };
    let token_score = token_overlap_query(query_projection, candidate_projection);
    if direct_score == 0.0 && token_score == 0.0 && caption_score == 0.0 && heading_score == 0.0 {
        return None;
    }
    let mut reasons = vec![
        resolve_reason(
            ResolveReasonCode::DirectText,
            direct_score,
            0.5,
            matched_range
                .as_ref()
                .map(|_| "normalized_substring".to_owned()),
        ),
        resolve_reason(
            ResolveReasonCode::TokenOverlap,
            token_score,
            0.2,
            (token_score > 0.0).then(|| "normalized_alphanumeric_tokens".to_owned()),
        ),
        resolve_reason(
            ResolveReasonCode::CaptionText,
            caption_score,
            0.15,
            caption_evidence,
        ),
        resolve_reason(
            ResolveReasonCode::HeadingText,
            heading_score,
            0.1,
            heading_evidence,
        ),
    ];
    if kind.is_some() {
        reasons.push(resolve_reason(
            ResolveReasonCode::KindConstraint,
            1.0,
            0.03,
            Some(format!("{:?}", candidate.object.kind).to_lowercase()),
        ));
    }
    if pages.is_some() {
        let matched_page = pages.and_then(|range| {
            candidate
                .object
                .fragments()
                .into_iter()
                .map(|(page, _)| page)
                .find(|page| range.contains(*page))
        });
        reasons.push(resolve_reason(
            ResolveReasonCode::PageConstraint,
            1.0,
            0.02,
            matched_page.map(|page| format!("page:{page}")),
        ));
    }
    let score = round_score(reasons.iter().map(|reason| reason.contribution).sum());
    if score == 0.0 {
        return None;
    }
    Some(ResolveCandidate {
        object: candidate.object.clone(),
        score,
        reasons,
        matched_range,
    })
}

fn resolve_reason(
    code: ResolveReasonCode,
    score: f64,
    weight: f64,
    evidence: Option<String>,
) -> ResolveReason {
    ResolveReason {
        code,
        score: round_score(score),
        weight,
        contribution: round_score(score * weight),
        evidence,
    }
}

fn lexical_relation_projected(query: &QueryLexicalProjection, text: &LexicalProjection) -> f64 {
    if query.normalized.is_empty() || text.normalized.is_empty() {
        return 0.0;
    }
    if text.normalized == query.normalized {
        1.0
    } else if text.normalized.contains(&query.normalized)
        || query.normalized.contains(&text.normalized)
    {
        0.9
    } else {
        token_overlap_query(query, text)
    }
}

fn is_combining_mark(character: char) -> bool {
    matches!(
        character,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

enum FoldedBase {
    Skip,
    Single(char),
    Str(&'static str),
}

fn fold_unicode_base(character: char) -> FoldedBase {
    if is_combining_mark(character) {
        return FoldedBase::Skip;
    }
    match character {
        '\u{00C0}'..='\u{00C5}'
        | '\u{00E0}'..='\u{00E5}'
        | '\u{0100}'..='\u{0105}'
        | '\u{01CD}'..='\u{01CE}'
        | '\u{01DE}'..='\u{01E1}'
        | '\u{01FA}'..='\u{01FB}'
        | '\u{0200}'..='\u{0203}'
        | '\u{0226}'..='\u{0227}'
        | '\u{1E00}'..='\u{1E01}'
        | '\u{1E9A}'
        | '\u{1EA0}'..='\u{1EB7}'
        | '\u{2C65}' => FoldedBase::Single('a'),
        '\u{00C6}' | '\u{00E6}' | '\u{01E2}' | '\u{01E3}' | '\u{01FC}' | '\u{01FD}' => {
            FoldedBase::Str("ae")
        }
        '\u{0180}' | '\u{0183}' | '\u{1E02}'..='\u{1E07}' => FoldedBase::Single('b'),
        '\u{00C7}'
        | '\u{00E7}'
        | '\u{0106}'..='\u{010D}'
        | '\u{0188}'
        | '\u{023C}'
        | '\u{1E08}'..='\u{1E09}' => FoldedBase::Single('c'),
        '\u{00D0}'
        | '\u{00F0}'
        | '\u{010E}'..='\u{0111}'
        | '\u{018C}'
        | '\u{0221}'
        | '\u{1E0A}'..='\u{1E13}' => FoldedBase::Single('d'),
        '\u{01C4}'..='\u{01C6}' | '\u{01F1}'..='\u{01F3}' => FoldedBase::Str("dz"),
        '\u{00C8}'..='\u{00CB}'
        | '\u{00E8}'..='\u{00EB}'
        | '\u{0112}'..='\u{011B}'
        | '\u{0204}'..='\u{0207}'
        | '\u{0228}'..='\u{0229}'
        | '\u{0247}'
        | '\u{1E14}'..='\u{1E1D}'
        | '\u{1EB8}'..='\u{1EC7}' => FoldedBase::Single('e'),
        '\u{0192}' | '\u{1E1E}'..='\u{1E1F}' => FoldedBase::Single('f'),
        '\u{FB00}' => FoldedBase::Str("ff"),
        '\u{FB01}' => FoldedBase::Str("fi"),
        '\u{FB02}' => FoldedBase::Str("fl"),
        '\u{FB03}' => FoldedBase::Str("ffi"),
        '\u{FB04}' => FoldedBase::Str("ffl"),
        '\u{011C}'..='\u{0123}'
        | '\u{01E4}'..='\u{01E7}'
        | '\u{01F4}'..='\u{01F5}'
        | '\u{1E20}'..='\u{1E21}' => FoldedBase::Single('g'),
        '\u{0124}'..='\u{0127}'
        | '\u{021E}'..='\u{021F}'
        | '\u{1E22}'..='\u{1E2B}'
        | '\u{1E96}' => FoldedBase::Single('h'),
        '\u{0195}' => FoldedBase::Str("hv"),
        '\u{00CC}'..='\u{00CF}'
        | '\u{00EC}'..='\u{00EF}'
        | '\u{0128}'..='\u{0131}'
        | '\u{01CF}'..='\u{01D0}'
        | '\u{0208}'..='\u{020B}'
        | '\u{1E2C}'..='\u{1E2F}'
        | '\u{1EC8}'..='\u{1ECB}' => FoldedBase::Single('i'),
        '\u{0132}' | '\u{0133}' => FoldedBase::Str("ij"),
        '\u{0134}'..='\u{0135}' | '\u{01F0}' | '\u{0237}' | '\u{0249}' => FoldedBase::Single('j'),
        '\u{0136}'..='\u{0138}'
        | '\u{0199}'
        | '\u{01E8}'..='\u{01E9}'
        | '\u{1E30}'..='\u{1E35}' => FoldedBase::Single('k'),
        '\u{0139}'..='\u{0142}' | '\u{019A}' | '\u{0234}' | '\u{1E36}'..='\u{1E3D}' => {
            FoldedBase::Single('l')
        }
        '\u{01C7}'..='\u{01C9}' => FoldedBase::Str("lj"),
        '\u{1EFA}' | '\u{1EFB}' => FoldedBase::Str("ll"),
        '\u{1E3E}'..='\u{1E43}' => FoldedBase::Single('m'),
        '\u{00D1}'
        | '\u{00F1}'
        | '\u{0143}'..='\u{014B}'
        | '\u{019E}'
        | '\u{01F8}'..='\u{01F9}'
        | '\u{0235}'
        | '\u{1E44}'..='\u{1E4B}' => FoldedBase::Single('n'),
        '\u{01CA}'..='\u{01CC}' => FoldedBase::Str("nj"),
        '\u{00D2}'..='\u{00D6}'
        | '\u{00D8}'
        | '\u{00F2}'..='\u{00F6}'
        | '\u{00F8}'
        | '\u{014C}'..='\u{0151}'
        | '\u{01A0}'..='\u{01A1}'
        | '\u{01D1}'..='\u{01D2}'
        | '\u{01EA}'..='\u{01ED}'
        | '\u{01FE}'..='\u{01FF}'
        | '\u{020C}'..='\u{020F}'
        | '\u{022A}'..='\u{0231}'
        | '\u{1E4C}'..='\u{1E53}'
        | '\u{1ECC}'..='\u{1EE3}' => FoldedBase::Single('o'),
        '\u{0152}' | '\u{0153}' => FoldedBase::Str("oe"),
        '\u{01A2}' | '\u{01A3}' => FoldedBase::Str("oi"),
        '\u{0222}' | '\u{0223}' => FoldedBase::Str("ou"),
        '\u{01A5}' | '\u{1E54}'..='\u{1E57}' => FoldedBase::Single('p'),
        '\u{024B}' => FoldedBase::Single('q'),
        '\u{0154}'..='\u{0159}'
        | '\u{0210}'..='\u{0213}'
        | '\u{024D}'
        | '\u{1E58}'..='\u{1E5F}' => FoldedBase::Single('r'),
        '\u{015A}'..='\u{0161}'
        | '\u{017F}'
        | '\u{0218}'..='\u{0219}'
        | '\u{023F}'
        | '\u{1E60}'..='\u{1E69}'
        | '\u{1E9B}'..='\u{1E9D}' => FoldedBase::Single('s'),
        '\u{00DF}' | '\u{1E9E}' => FoldedBase::Str("ss"),
        '\u{FB05}' | '\u{FB06}' => FoldedBase::Str("st"),
        '\u{0162}'..='\u{0167}'
        | '\u{01AB}'
        | '\u{01AD}'
        | '\u{021A}'..='\u{021B}'
        | '\u{0236}'
        | '\u{1E6A}'..='\u{1E71}'
        | '\u{1E97}'
        | '\u{2C66}' => FoldedBase::Single('t'),
        '\u{00DE}' | '\u{00FE}' => FoldedBase::Str("th"),
        '\u{00D9}'..='\u{00DC}'
        | '\u{00F9}'..='\u{00FC}'
        | '\u{0168}'..='\u{0173}'
        | '\u{01AF}'..='\u{01B0}'
        | '\u{01D3}'..='\u{01DC}'
        | '\u{0214}'..='\u{0217}'
        | '\u{0289}'
        | '\u{1E72}'..='\u{1E7B}'
        | '\u{1EE4}'..='\u{1EF1}' => FoldedBase::Single('u'),
        '\u{1E7C}'..='\u{1E7F}' | '\u{1EFC}'..='\u{1EFD}' => FoldedBase::Single('v'),
        '\u{0174}'..='\u{0175}' | '\u{1E80}'..='\u{1E89}' | '\u{1E98}' => FoldedBase::Single('w'),
        '\u{1E8A}'..='\u{1E8D}' => FoldedBase::Single('x'),
        '\u{00DD}'
        | '\u{00FD}'
        | '\u{00FF}'
        | '\u{0176}'..='\u{0178}'
        | '\u{01B4}'
        | '\u{0232}'..='\u{0233}'
        | '\u{024F}'
        | '\u{1E8E}'..='\u{1E8F}'
        | '\u{1E99}'
        | '\u{1EF2}'..='\u{1EF9}'
        | '\u{1EFE}'..='\u{1EFF}' => FoldedBase::Single('y'),
        '\u{0179}'..='\u{017E}'
        | '\u{01B6}'
        | '\u{0225}'
        | '\u{0240}'
        | '\u{1E90}'..='\u{1E95}' => FoldedBase::Single('z'),
        other => FoldedBase::Single(other),
    }
}

fn push_normalized_char(
    normalized: &mut Vec<char>,
    source_indices: &mut Vec<usize>,
    pending_space: &mut bool,
    index: usize,
    ch: char,
) {
    if ch.is_alphanumeric() {
        if *pending_space && !normalized.is_empty() {
            normalized.push(' ');
            source_indices.push(index);
        }
        normalized.push(ch);
        source_indices.push(index);
        *pending_space = false;
    } else {
        *pending_space = true;
    }
}

fn push_normalized_str(normalized: &mut String, pending_space: &mut bool, ch: char) {
    if ch.is_alphanumeric() {
        if *pending_space && !normalized.is_empty() {
            normalized.push(' ');
        }
        normalized.push(ch);
        *pending_space = false;
    } else {
        *pending_space = true;
    }
}

fn normalize_lexical(value: &str) -> String {
    let mut normalized = String::new();
    let mut pending_space = false;
    for character in value.chars().flat_map(char::to_lowercase) {
        match fold_unicode_base(character) {
            FoldedBase::Skip => {}
            FoldedBase::Single(ch) => push_normalized_str(&mut normalized, &mut pending_space, ch),
            FoldedBase::Str(expanded) => {
                for ch in expanded.chars() {
                    push_normalized_str(&mut normalized, &mut pending_space, ch);
                }
            }
        }
    }
    normalized
}

fn extend_combining_end(text: &str, end_char: usize) -> usize {
    let extra = text
        .chars()
        .skip(end_char)
        .take_while(|ch| is_combining_mark(*ch))
        .count();
    end_char + extra
}

fn token_overlap_query(query: &QueryLexicalProjection, text: &LexicalProjection) -> f64 {
    if query.tokens.is_empty() {
        return 0.0;
    }
    let matches = query.tokens.intersection(&text.tokens).count();
    matches as f64 / query.tokens.len() as f64
}

fn find_casefold_lazy(text: &str, query_projection: &QueryLexicalProjection) -> Option<TextMatch> {
    if query_projection.casefolded.is_empty() {
        return None;
    }
    let (casefolded, casefold_map) = casefold_chars(text);
    if query_projection.casefolded.len() > casefolded.len() {
        return None;
    }
    let start = casefolded
        .windows(query_projection.casefolded.len())
        .position(|window| window == query_projection.casefolded.as_slice())?;
    let start_char = *casefold_map.get(start)?;
    let raw_end_char = casefold_map
        .get(start + query_projection.casefolded.len() - 1)?
        .checked_add(1)?;
    let end_char = extend_combining_end(text, raw_end_char);
    let matched = text
        .chars()
        .skip(start_char)
        .take(end_char - start_char)
        .collect();
    Some(TextMatch {
        start_char,
        end_char,
        text: matched,
    })
}

fn find_normalized_lazy(
    text: &str,
    query_projection: &QueryLexicalProjection,
) -> Option<TextMatch> {
    if query_projection.normalized_chars.is_empty() {
        return None;
    }
    let (normalized_chars, normalized_map) = normalized_chars_with_map(text);
    if query_projection.normalized_chars.len() > normalized_chars.len() {
        return None;
    }
    let start = normalized_chars
        .windows(query_projection.normalized_chars.len())
        .position(|window| window == query_projection.normalized_chars.as_slice())?;
    let start_char = *normalized_map.get(start)?;
    let raw_end_char = normalized_map
        .get(start + query_projection.normalized_chars.len() - 1)?
        .checked_add(1)?;
    let end_char = extend_combining_end(text, raw_end_char);
    let matched = text
        .chars()
        .skip(start_char)
        .take(end_char - start_char)
        .collect();
    Some(TextMatch {
        start_char,
        end_char,
        text: matched,
    })
}

fn normalized_chars_with_map(value: &str) -> (Vec<char>, Vec<usize>) {
    let mut normalized = Vec::new();
    let mut source_indices = Vec::new();
    let mut pending_space = false;
    for (index, character) in value.chars().enumerate() {
        for lowered in character.to_lowercase() {
            match fold_unicode_base(lowered) {
                FoldedBase::Skip => {}
                FoldedBase::Single(ch) => push_normalized_char(
                    &mut normalized,
                    &mut source_indices,
                    &mut pending_space,
                    index,
                    ch,
                ),
                FoldedBase::Str(expanded) => {
                    for ch in expanded.chars() {
                        push_normalized_char(
                            &mut normalized,
                            &mut source_indices,
                            &mut pending_space,
                            index,
                            ch,
                        );
                    }
                }
            }
        }
    }
    (normalized, source_indices)
}

fn casefold_chars(value: &str) -> (Vec<char>, Vec<usize>) {
    let mut folded = Vec::new();
    let mut source_indices = Vec::new();
    for (index, character) in value.chars().enumerate() {
        for lowered in character.to_lowercase() {
            folded.push(lowered);
            source_indices.push(index);
        }
    }
    (folded, source_indices)
}

fn round_score(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

fn semantic_object_cmp(left: &SemanticObject, right: &SemanticObject) -> Ordering {
    left.page
        .unwrap_or(u32::MAX)
        .cmp(&right.page.unwrap_or(u32::MAX))
        .then_with(|| left.reading_order.cmp(&right.reading_order))
        .then_with(|| left.id.cmp(&right.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use docsight_core::{
        Block, BlockContinuation, DocumentMetadata, HeadingBlock, LayoutFlags, Overlay, Page,
        ParagraphBlock, SourceSpan, TableBlock, TableCell, TrackedChanges,
    };

    fn source(path: &str) -> SourceSpan {
        SourceSpan::new(path)
    }

    fn block(
        id: &str,
        kind: BlockKind,
        page: u32,
        bbox: Rect,
        reading_order: u32,
        content: BlockContent,
    ) -> Block {
        Block {
            id: ObjectId::from_raw(id).unwrap_or(ObjectId::EMPTY),
            kind,
            page: Some(page),
            bbox: Some(bbox),
            z_index: 0,
            reading_order,
            source: source("word/document.xml"),
            confidence: 1.0,
            flags: LayoutFlags::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content,
        }
    }

    fn document() -> Result<Document, DocsightError> {
        let heading = block(
            "h_revenue",
            BlockKind::Heading,
            1,
            Rect::new(10.0, 10.0, 100.0, 20.0)?,
            1,
            BlockContent::Heading(HeadingBlock {
                level: 1,
                text: "Revenue".to_owned(),
                style_id: Some("Heading1".to_owned()),
            }),
        );
        let paragraph = block(
            "p_intro",
            BlockKind::Paragraph,
            1,
            Rect::new(10.0, 24.0, 100.0, 34.0)?,
            2,
            BlockContent::Paragraph(ParagraphBlock {
                text: "Quarterly results".to_owned(),
                style_id: None,
            }),
        );
        let table = block(
            "tbl_revenue",
            BlockKind::Table,
            1,
            Rect::new(10.0, 40.0, 100.0, 80.0)?,
            3,
            BlockContent::Table(TableBlock {
                rows: 1,
                columns: 1,
                header_rows: 0,
                cells: Vec::new(),
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            }),
        );
        let table_paragraph = block(
            "p_table_cell",
            BlockKind::Paragraph,
            1,
            Rect::new(20.0, 50.0, 60.0, 60.0)?,
            4,
            BlockContent::Paragraph(ParagraphBlock {
                text: "Cell evidence".to_owned(),
                style_id: None,
            }),
        );
        let caption = block(
            "p_caption",
            BlockKind::Paragraph,
            1,
            Rect::new(10.0, 90.0, 100.0, 100.0)?,
            5,
            BlockContent::Paragraph(ParagraphBlock {
                text: "Figure caption".to_owned(),
                style_id: Some("Caption".to_owned()),
            }),
        );
        Ok(Document {
            version: docsight_core::IrVersion::current(),
            id: "doc_test".to_owned(),
            sha256: "0".repeat(64),
            format: DocumentFormat::Docx,
            size_bytes: 1,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: Vec::new(),
            pages: vec![Page {
                number: 1,
                width_pt: 120.0,
                height_pt: 120.0,
                rotation: 0,
                user_unit: 1.0,
                block_ids: vec![
                    heading.id,
                    paragraph.id,
                    table.id,
                    table_paragraph.id,
                    caption.id,
                ],
                section_index: None,
                continued_block_ids: Vec::new(),
                overlays: vec![Overlay {
                    id: ObjectId::from_raw("wm_page")?,
                    kind: OverlayKind::Watermark,
                    page: 1,
                    bbox: Some(Rect::new(10.0, 35.0, 100.0, 85.0)?),
                    text: "DRAFT".to_owned(),
                    source: source("word/header1.xml"),
                    subtype: None,
                    author: None,
                    subject: None,
                    modified: None,
                    in_reply_to: None,
                    quad_points: Vec::new(),
                    confidence: None,
                }],
            }],
            blocks: vec![heading, paragraph, table, table_paragraph, caption],
            resources: Vec::new(),
            links: Vec::new(),
            comments: Vec::new(),
            tracked_changes: TrackedChanges::default(),
            warnings: Vec::new(),
            outlines: Vec::new(),
            page_labels: Vec::new(),
            structure_tree: Vec::new(),
            form_fields: Vec::new(),
            xmp_metadata: None,
            attachments: Vec::new(),
            bookmarks: Vec::new(),
            font_table: Vec::new(),
            custom_xml_parts: Vec::new(),
        })
    }

    #[test]
    fn query_below_uses_canonical_page_geometry() -> Result<(), Box<dyn std::error::Error>> {
        let result =
            execute_spatial_query(&document()?, "table below(heading contains(\"Revenue\"))")?;
        assert_eq!(result.result.total_matches, 1);
        assert_eq!(result.result.matches[0].object.id.as_str(), "tbl_revenue");
        assert_eq!(
            result.result.matches[0]
                .relation
                .as_ref()
                .ok_or("missing relation")?
                .anchor
                .as_str(),
            "h_revenue"
        );
        Ok(())
    }

    #[test]
    fn distance_query_requires_points() -> Result<(), Box<dyn std::error::Error>> {
        let result = execute_spatial_query(&document()?, "object distance-to(tbl_revenue) < 24px");
        assert!(matches!(result, Err(DocsightError::InvalidArgument { .. })));
        Ok(())
    }

    #[test]
    fn spatial_operators_return_explicit_anchor_relations() -> Result<(), Box<dyn std::error::Error>>
    {
        let document = document()?;
        let above = execute_spatial_query(&document, "paragraph above(table)")?;
        assert!(
            above
                .result
                .matches
                .iter()
                .any(|item| item.object.id.as_str() == "p_intro")
        );
        let inside = execute_spatial_query(&document, "paragraph inside(table)")?;
        assert!(
            inside
                .result
                .matches
                .iter()
                .any(|item| item.object.id.as_str() == "p_table_cell")
        );
        let overlaps = execute_spatial_query(&document, "table overlaps(watermark)")?;
        assert_eq!(overlaps.result.matches[0].object.id.as_str(), "tbl_revenue");
        assert_eq!(
            overlaps.result.matches[0]
                .relation
                .as_ref()
                .ok_or("missing relation")?
                .kind,
            QueryRelation::Overlaps
        );
        let nearest = execute_spatial_query(&document, "table nearest(caption)")?;
        assert_eq!(
            nearest.result.matches[0]
                .relation
                .as_ref()
                .ok_or("missing relation")?
                .anchor
                .as_str(),
            "p_caption"
        );
        Ok(())
    }

    #[test]
    fn page_scoped_queries_use_continuation_geometry() -> Result<(), Box<dyn std::error::Error>> {
        let mut document = document()?;
        document.blocks[0].continuations.push(BlockContinuation {
            page: 2,
            bbox: Rect::new(10.0, 10.0, 100.0, 20.0)?,
            text_start_char: 1,
        });
        document.blocks[1].continuations.push(BlockContinuation {
            page: 2,
            bbox: Rect::new(10.0, 30.0, 100.0, 40.0)?,
            text_start_char: 1,
        });
        document.pages.push(Page {
            number: 2,
            width_pt: 120.0,
            height_pt: 120.0,
            rotation: 0,
            user_unit: 1.0,
            block_ids: Vec::new(),
            section_index: None,
            continued_block_ids: vec![document.blocks[0].id, document.blocks[1].id],
            overlays: Vec::new(),
        });

        let spatial = execute_spatial_query(&document, "page[2] paragraph below(heading)")?;
        assert_eq!(spatial.result.total_matches, 1);
        assert_eq!(spatial.result.matches[0].object.id.as_str(), "p_intro");

        let resolved = resolve(
            &document,
            "Quarterly results",
            Some(SemanticKind::Paragraph),
            Some(PageRange::new(2, 2)?),
        )?;
        assert_eq!(resolved.total_candidates, 1);
        let page_reason = resolved.candidates[0]
            .reasons
            .iter()
            .find(|reason| reason.code == ResolveReasonCode::PageConstraint)
            .ok_or("page constraint reason")?;
        assert_eq!(page_reason.evidence.as_deref(), Some("page:2"));
        Ok(())
    }

    #[test]
    fn fuzz_spatial_dql_parser_never_panics() -> Result<(), Box<dyn std::error::Error>> {
        let document = document()?;
        let mut state = 0x9e37_79b9_u32;
        for length in 0..512 {
            let mut input = Vec::with_capacity(length);
            for _ in 0..length {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                input.push((state >> 24) as u8);
            }
            let input = String::from_utf8_lossy(&input);
            let _ = execute_spatial_query(&document, &input);
        }
        Ok(())
    }

    #[test]
    fn focus_includes_target_parent_and_neighbors() -> Result<(), Box<dyn std::error::Error>> {
        let result = focus_object(&document()?, "tbl_revenue", false)?;
        assert_eq!(result.scope_pages, vec![1]);
        assert!(result.objects.iter().any(|entry| {
            entry.object.id.as_str() == "tbl_revenue"
                && entry
                    .relationships
                    .iter()
                    .any(|relationship| relationship.role == ViewportRole::Target)
        }));
        assert!(result.objects.iter().any(|entry| {
            entry.object.id.as_str() == "h_revenue"
                && entry
                    .relationships
                    .iter()
                    .any(|relationship| relationship.role == ViewportRole::ParentHeading)
        }));
        assert_eq!(result.visual_references[0].dpi, 36);
        assert!(!result.visual_references[0].artifact_available);
        Ok(())
    }

    #[test]
    fn focus_page_range_keeps_empty_pages_addressable() -> Result<(), Box<dyn std::error::Error>> {
        let mut document = document()?;
        document.pages.push(Page {
            number: 2,
            width_pt: 120.0,
            height_pt: 120.0,
            rotation: 0,
            user_unit: 1.0,
            block_ids: Vec::new(),
            section_index: None,
            continued_block_ids: Vec::new(),
            overlays: Vec::new(),
        });
        let result = focus_pages(&document, PageRange::new(2, 2)?)?;
        assert_eq!(result.scope_pages, vec![2]);
        assert!(result.objects.is_empty());
        assert_eq!(result.visual_references[0].page, 2);
        Ok(())
    }

    #[test]
    fn focus_page_range_rejects_unbounded_existing_page_sets()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut document = document()?;
        for number in 2..=33 {
            document.pages.push(Page {
                number,
                width_pt: 120.0,
                height_pt: 120.0,
                rotation: 0,
                user_unit: 1.0,
                block_ids: Vec::new(),
                section_index: None,
                continued_block_ids: Vec::new(),
                overlays: Vec::new(),
            });
        }
        let result = focus_pages(&document, PageRange::new(1, 33)?)?;
        assert_eq!(result.scope_pages.len(), 33);
        Ok(())
    }

    #[test]
    fn resolve_ranks_direct_text_with_explainable_components()
    -> Result<(), Box<dyn std::error::Error>> {
        let result = resolve(
            &document()?,
            "quarterly-results",
            Some(SemanticKind::Paragraph),
            None,
        )?;
        assert_eq!(result.status, ResolveStatus::Resolved);
        assert_eq!(result.candidates[0].object.id.as_str(), "p_intro");
        assert!(result.candidates[0].matched_range.is_some());
        assert!(result.candidates[0].reasons.iter().any(|reason| {
            reason.code == ResolveReasonCode::DirectText && reason.contribution > 0.0
        }));
        assert!(result.candidates[0].reasons.iter().any(|reason| {
            reason.code == ResolveReasonCode::KindConstraint && reason.score == 1.0
        }));
        Ok(())
    }

    #[test]
    fn resolve_exposes_ties_and_absent_lexical_evidence() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut document = document()?;
        let mut duplicate = document.find_block("p_intro").ok_or("paragraph")?.clone();
        duplicate.id = ObjectId::from_raw("p_duplicate")?;
        duplicate.reading_order = 6;
        document.blocks.push(duplicate);
        let ambiguous = resolve(
            &document,
            "Quarterly results",
            Some(SemanticKind::Paragraph),
            None,
        )?;
        assert_eq!(ambiguous.status, ResolveStatus::Ambiguous);
        assert_eq!(ambiguous.candidates.len(), 2);

        let absent = resolve(
            &document,
            "nonexistent descriptor",
            Some(SemanticKind::Table),
            None,
        )?;
        assert_eq!(absent.status, ResolveStatus::NoMatch);
        assert!(absent.candidates.is_empty());
        Ok(())
    }

    #[test]
    fn resolve_single_weak_candidate_is_low_confidence() -> Result<(), Box<dyn std::error::Error>> {
        let paragraph = block(
            "p_due",
            BlockKind::Paragraph,
            1,
            Rect::new(10.0, 24.0, 100.0, 34.0)?,
            2,
            BlockContent::Paragraph(ParagraphBlock {
                text: "Date of issue January 1, 2026 Date due".to_owned(),
                style_id: None,
            }),
        );
        let mut document = document()?;
        document.blocks = vec![paragraph.clone()];
        document.pages[0].block_ids = vec![paragraph.id];
        let result = resolve(&document, "Amount due", None, None)?;
        assert_eq!(result.candidates.len(), 1);
        assert_eq!(result.status, ResolveStatus::LowConfidence);
        Ok(())
    }

    #[test]
    fn resolve_full_phrase_outranks_partial_word_match() -> Result<(), Box<dyn std::error::Error>> {
        let paragraph = block(
            "p_due",
            BlockKind::Paragraph,
            1,
            Rect::new(10.0, 24.0, 100.0, 34.0)?,
            2,
            BlockContent::Paragraph(ParagraphBlock {
                text: "Date of issue January 1, 2026 Date due".to_owned(),
                style_id: None,
            }),
        );
        let table = block(
            "tbl_due",
            BlockKind::Table,
            1,
            Rect::new(10.0, 40.0, 100.0, 80.0)?,
            3,
            BlockContent::Table(TableBlock {
                rows: 1,
                columns: 1,
                header_rows: 0,
                cells: vec![TableCell {
                    id: ObjectId::from_raw("cell_due")?,
                    row: 0,
                    column: 0,
                    row_span: 1,
                    column_span: 1,
                    bbox: None,
                    page: None,
                    continuations: Vec::new(),
                    format: Default::default(),
                    text: "Amount due".to_owned(),
                    blocks: Vec::new(),
                    source: source("pdf::page[1]::table::cell[0,0]"),
                }],
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: Some("ruled".to_owned()),
            }),
        );
        let mut document = document()?;
        document.blocks = vec![paragraph, table];
        document.pages[0].block_ids =
            vec![ObjectId::from_raw("p_due")?, ObjectId::from_raw("tbl_due")?];
        let result = resolve(&document, "Amount due", None, None)?;
        assert_eq!(result.status, ResolveStatus::Resolved);
        assert_eq!(result.candidates[0].object.id.as_str(), "tbl_due");
        Ok(())
    }

    #[test]
    fn peek_and_context_use_canonical_relationships_without_pixels()
    -> Result<(), Box<dyn std::error::Error>> {
        let document = document()?;
        let peek = peek_object(&document, "tbl_revenue", true)?;
        assert_eq!(
            peek.target,
            PeekTarget::Object {
                id: ObjectId::from_raw("tbl_revenue")?
            }
        );
        assert!(peek.objects.iter().any(|entry| {
            entry.object.id.as_str() == "h_revenue"
                && entry
                    .relationships
                    .iter()
                    .any(|relationship| relationship.role == ViewportRole::ParentHeading)
        }));
        let context = context_neighborhood(&document, "tbl_revenue", true)?;
        assert_eq!(context.visual_references.len(), 1);
        assert!(!context.visual_references[0].artifact_available);
        Ok(())
    }

    #[test]
    fn spatial_queries_with_sidecar_index_match_brute_force()
    -> Result<(), Box<dyn std::error::Error>> {
        let document = document()?;
        let raw = SpatialSidecarIndex::build(&document)?.to_bytes()?;
        let index = SpatialSidecarIndex::from_bytes(&raw)?;
        for query in [
            "paragraph below(heading)",
            "heading above(table)",
            "paragraph above(table)",
            "paragraph inside(table)",
            "table overlaps(watermark)",
            "table nearest(caption)",
            "paragraph nearest(table)",
            "object nearest(figure)",
        ] {
            let expected = execute_spatial_query(&document, query)?;
            let actual = execute_spatial_query_with_index(&document, query, &index)?;
            assert_eq!(actual, expected, "query={query}");
        }
        let mut wrong = document.clone();
        wrong.sha256 = "e".repeat(64);
        assert!(execute_spatial_query_with_index(&wrong, "heading above table", &index).is_err());
        Ok(())
    }

    #[test]
    fn spatial_queries_match_on_zero_area_and_boundary_touching_rects()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut doc = document()?;
        let line_top = block(
            "p_line_top",
            BlockKind::Paragraph,
            1,
            Rect {
                x0: 20.0,
                y0: 10.0,
                x1: 200.0,
                y1: 10.0,
            },
            1,
            BlockContent::Paragraph(ParagraphBlock {
                text: "top edge".to_owned(),
                style_id: None,
            }),
        );
        let line_bottom = block(
            "p_line_bottom",
            BlockKind::Paragraph,
            1,
            Rect {
                x0: 20.0,
                y0: 10.0,
                x1: 200.0,
                y1: 10.0,
            },
            2,
            BlockContent::Paragraph(ParagraphBlock {
                text: "same edge".to_owned(),
                style_id: None,
            }),
        );
        let box_container = block(
            "tbl_box",
            BlockKind::Table,
            1,
            Rect::new(10.0, 5.0, 220.0, 20.0)?,
            3,
            BlockContent::Table(TableBlock {
                rows: 1,
                columns: 1,
                header_rows: 0,
                cells: Vec::new(),
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: Some("ruled".to_owned()),
            }),
        );
        doc.blocks = vec![line_top, line_bottom, box_container];
        doc.pages[0].block_ids = vec![
            ObjectId::from_raw("p_line_top")?,
            ObjectId::from_raw("p_line_bottom")?,
            ObjectId::from_raw("tbl_box")?,
        ];
        let index = SpatialSidecarIndex::build(&doc)?;
        for query in [
            "paragraph above(paragraph)",
            "paragraph below(paragraph)",
            "paragraph inside(table)",
            "paragraph overlaps(table)",
            "paragraph nearest(table)",
        ] {
            let expected = execute_spatial_query(&doc, query)?;
            let actual = execute_spatial_query_with_index(&doc, query, &index)?;
            assert_eq!(actual, expected, "query={query}");
            if query == "paragraph above(paragraph)"
                || query == "paragraph below(paragraph)"
                || query == "paragraph inside(table)"
            {
                assert!(
                    !actual.result.matches.is_empty(),
                    "expected non-empty matches for {query}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn spatial_reader_matches_and_bypasses_cartesian_comparison_cap()
    -> Result<(), Box<dyn std::error::Error>> {
        let base_doc = document()?;
        let raw = SpatialSidecarIndex::build(&base_doc)?.to_bytes()?;
        let reader_src: std::sync::Arc<dyn docsight_core::ByteSource> =
            std::sync::Arc::new(docsight_core::MemByteSource::from(raw.as_slice()));
        let reader = SpatialSidecarReader::open(reader_src)?;
        for query in [
            "paragraph below(heading)",
            "heading above(table)",
            "paragraph above(table)",
            "paragraph inside(table)",
            "table overlaps(watermark)",
            "table nearest(caption)",
        ] {
            let expected = execute_spatial_query(&base_doc, query)?;
            let actual = execute_spatial_query_with_reader(&base_doc, query, &reader)?;
            assert_eq!(actual, expected, "query={query}");
        }

        let mut large_doc = base_doc;
        large_doc.blocks.clear();
        large_doc.pages[0].overlays.clear();
        large_doc.pages[0].block_ids.clear();
        large_doc.pages[0].width_pt = 20_000.0;
        large_doc.pages[0].height_pt = 20_000.0;
        for idx in 0..1_050_u32 {
            let x = (idx as f32) * 10.0;
            let p = block(
                &format!("p_{idx}"),
                BlockKind::Paragraph,
                1,
                Rect::new(x, 10.0, x + 5.0, 20.0)?,
                idx * 2 + 1,
                BlockContent::Paragraph(ParagraphBlock {
                    text: format!("p {idx}"),
                    style_id: None,
                }),
            );
            let t = block(
                &format!("tbl_{idx}"),
                BlockKind::Table,
                1,
                Rect::new(x, 40.0, x + 5.0, 60.0)?,
                idx * 2 + 2,
                BlockContent::Table(TableBlock {
                    rows: 1,
                    columns: 1,
                    header_rows: 0,
                    cells: Vec::new(),
                    column_widths_pt: None,
                    row_heights_pt: Vec::new(),
                    cant_split_rows: Vec::new(),
                    detector: None,
                }),
            );
            large_doc.pages[0].block_ids.push(p.id);
            large_doc.pages[0].block_ids.push(t.id);
            large_doc.blocks.push(p);
            large_doc.blocks.push(t);
        }
        let unindexed = execute_spatial_query(&large_doc, "paragraph above(table)")?;
        assert_eq!(unindexed.result.total_matches, 1_050);
        let large_raw = SpatialSidecarIndex::build(&large_doc)?.to_bytes()?;
        let large_src: std::sync::Arc<dyn docsight_core::ByteSource> =
            std::sync::Arc::new(docsight_core::MemByteSource::from(large_raw.as_slice()));
        let large_reader = SpatialSidecarReader::open(large_src)?;
        let indexed =
            execute_spatial_query_with_reader(&large_doc, "paragraph above(table)", &large_reader)?;
        assert_eq!(indexed.result.total_matches, 1_050);

        let mut tampered = large_raw;
        if let Some(last) = tampered.last_mut() {
            *last ^= 0x01;
        }
        let tampered_src: std::sync::Arc<dyn docsight_core::ByteSource> =
            std::sync::Arc::new(docsight_core::MemByteSource::from(tampered.as_slice()));
        let tampered_reader = SpatialSidecarReader::open(tampered_src)?;
        assert!(
            execute_spatial_query_with_reader(
                &large_doc,
                "paragraph above(table)",
                &tampered_reader,
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn resolve_scores_cross_page_captions() -> Result<(), Box<dyn std::error::Error>> {
        let mut doc = document()?;
        let table = block(
            "tbl_cross",
            BlockKind::Table,
            1,
            Rect::new(20.0, 40.0, 300.0, 120.0)?,
            10,
            BlockContent::Table(TableBlock {
                rows: 1,
                columns: 1,
                header_rows: 0,
                cells: vec![TableCell {
                    id: ObjectId::new("c", &doc.sha256, "tbl_cross/c0")?,
                    row: 0,
                    column: 0,
                    row_span: 1,
                    column_span: 1,
                    page: Some(1),
                    bbox: Some(Rect::new(20.0, 40.0, 300.0, 120.0)?),
                    continuations: Vec::new(),
                    format: Default::default(),
                    text: "Matrix values".to_owned(),
                    blocks: Vec::new(),
                    source: SourceSpan::new("tbl_cross/c0"),
                }],
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            }),
        );
        let caption = block(
            "cap_p2",
            BlockKind::Paragraph,
            2,
            Rect::new(20.0, 40.0, 300.0, 60.0)?,
            20,
            BlockContent::Paragraph(ParagraphBlock {
                text: "UniqueCrossPageCaptionLabel".to_owned(),
                style_id: Some("Caption".to_owned()),
            }),
        );
        doc.pages.push(Page {
            number: 2,
            width_pt: 612.0,
            height_pt: 792.0,
            rotation: 0,
            user_unit: 1.0,
            section_index: None,
            block_ids: vec![caption.id],
            continued_block_ids: Vec::new(),
            overlays: Vec::new(),
        });
        doc.pages[0].block_ids.push(table.id);
        let table_id = table.id;
        doc.blocks.push(table);
        doc.blocks.push(caption);

        let result = resolve(
            &doc,
            "UniqueCrossPageCaptionLabel",
            Some(SemanticKind::Table),
            Some(PageRange { start: 1, end: 1 }),
        )?;
        let candidate = result
            .candidates
            .iter()
            .find(|c| c.object.id == table_id)
            .ok_or("table candidate missing")?;
        let caption_reason = candidate
            .reasons
            .iter()
            .find(|r| r.code == ResolveReasonCode::CaptionText)
            .ok_or("caption reason missing")?;
        assert!((caption_reason.score - 0.5).abs() < 0.01);
        Ok(())
    }

    fn document_with_cells_and_links() -> Result<Document, Box<dyn std::error::Error>> {
        let mut doc = document()?;
        let cell_a = TableCell {
            id: ObjectId::new("c", &doc.sha256, "tbl_revenue/r0c0")?,
            row: 0,
            column: 0,
            row_span: 1,
            column_span: 1,
            bbox: Some(Rect::new(12.0, 42.0, 48.0, 58.0)?),
            page: Some(1),
            continuations: Vec::new(),
            format: Default::default(),
            text: "Item".to_owned(),
            blocks: Vec::new(),
            source: source("word/document.xml::tbl[1]/tr[1]/tc[1]"),
        };
        let cell_b = TableCell {
            id: ObjectId::new("c", &doc.sha256, "tbl_revenue/r0c1")?,
            row: 0,
            column: 1,
            row_span: 1,
            column_span: 1,
            bbox: Some(Rect::new(50.0, 42.0, 96.0, 58.0)?),
            page: Some(1),
            continuations: Vec::new(),
            format: Default::default(),
            text: "Total 2026".to_owned(),
            blocks: Vec::new(),
            source: source("word/document.xml::tbl[1]/tr[1]/tc[2]"),
        };
        let cell_c = TableCell {
            id: ObjectId::new("c", &doc.sha256, "tbl_revenue/r1c0")?,
            row: 1,
            column: 0,
            row_span: 1,
            column_span: 1,
            bbox: Some(Rect::new(12.0, 60.0, 48.0, 76.0)?),
            page: Some(1),
            continuations: Vec::new(),
            format: Default::default(),
            text: "North".to_owned(),
            blocks: Vec::new(),
            source: source("word/document.xml::tbl[1]/tr[2]/tc[1]"),
        };
        let cell_d = TableCell {
            id: ObjectId::new("c", &doc.sha256, "tbl_revenue/r1c1")?,
            row: 1,
            column: 1,
            row_span: 1,
            column_span: 1,
            bbox: Some(Rect::new(50.0, 60.0, 96.0, 76.0)?),
            page: Some(1),
            continuations: Vec::new(),
            format: Default::default(),
            text: "420".to_owned(),
            blocks: Vec::new(),
            source: source("word/document.xml::tbl[1]/tr[2]/tc[2]"),
        };
        if let BlockContent::Table(table) = &mut doc.blocks[2].content {
            table.rows = 2;
            table.columns = 2;
            table.header_rows = 1;
            table.cells = vec![cell_a, cell_b, cell_c, cell_d];
        }
        doc.links.push(Hyperlink {
            id: ObjectId::new("lnk", &doc.sha256, "link/ref1")?,
            text: "External Reference".to_owned(),
            target: "https://example.org/docs".to_owned(),
            is_external: true,
            page: Some(1),
            bbox: Some(Rect::new(10.0, 102.0, 90.0, 114.0)?),
            anchor_path: Some("word/document.xml".to_owned()),
            source: source("word/document.xml::hyperlink[1]"),
        });
        doc.links.push(Hyperlink {
            id: ObjectId::new("lnk", &doc.sha256, "link/ref2")?,
            text: "Internal Note".to_owned(),
            target: "#appendix".to_owned(),
            is_external: false,
            page: Some(1),
            bbox: Some(Rect::new(10.0, 115.0, 90.0, 119.0)?),
            anchor_path: None,
            source: source("word/document.xml::hyperlink[2]"),
        });
        Ok(doc)
    }

    #[test]
    fn table_cell_row_col_filters_and_invalid_targets() -> Result<(), Box<dyn std::error::Error>> {
        let doc = document_with_cells_and_links()?;
        let row0 = execute_spatial_query(&doc, "table_cell[row=0]")?;
        assert_eq!(row0.result.total_matches, 2);
        assert!(
            row0.result
                .matches
                .iter()
                .all(|m| m.object.kind == SemanticKind::TableCell)
        );
        let chained = execute_spatial_query(&doc, "table_cell[row=0][col>=1]")?;
        assert_eq!(chained.result.total_matches, 1);
        assert_eq!(chained.result.matches[0].object.text_snippet, "Total 2026");

        let lt = execute_spatial_query(&doc, "table_cell[row<1][col<1]")?;
        assert_eq!(lt.result.total_matches, 1);
        assert_eq!(lt.result.matches[0].object.text_snippet, "Item");

        let le = execute_spatial_query(&doc, "table_cell[row<=1][col>0]")?;
        assert_eq!(le.result.total_matches, 2);

        let gt = execute_spatial_query(&doc, "table_cell[row>0][col>=0]")?;
        assert_eq!(gt.result.total_matches, 2);

        let bad_target = execute_spatial_query(&doc, "paragraph[row=0]");
        assert!(matches!(
            bad_target,
            Err(DocsightError::InvalidArgument { .. })
        ));
        let bad_col_target = execute_spatial_query(&doc, "table[col=1]");
        assert!(matches!(
            bad_col_target,
            Err(DocsightError::InvalidArgument { .. })
        ));
        let bad_neg = execute_spatial_query(&doc, "table_cell[row=-1]");
        assert!(matches!(
            bad_neg,
            Err(DocsightError::InvalidArgument { .. })
        ));
        Ok(())
    }

    #[test]
    fn hyperlink_selector_matches_text_and_target_in_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let doc = document_with_cells_and_links()?;
        let all = execute_spatial_query(&doc, "hyperlink")?;
        assert_eq!(all.result.total_matches, 2);
        assert!(
            all.result
                .matches
                .iter()
                .all(|m| m.object.kind == SemanticKind::Hyperlink)
        );
        assert!(
            all.result.matches[0].object.reading_order < all.result.matches[1].object.reading_order
        );
        let by_target = execute_spatial_query(&doc, "hyperlink matches(\"^https://\")")?;
        assert_eq!(by_target.result.total_matches, 1);
        assert_eq!(
            by_target.result.matches[0].object.text_snippet,
            "External Reference"
        );
        let by_contains = execute_spatial_query(&doc, "hyperlink contains(\"#appendix\")")?;
        assert_eq!(by_contains.result.total_matches, 1);
        assert_eq!(
            by_contains.result.matches[0].object.text_snippet,
            "Internal Note"
        );
        Ok(())
    }

    #[test]
    fn matches_regex_predicate_and_compile_bounds() -> Result<(), Box<dyn std::error::Error>> {
        let doc = document_with_cells_and_links()?;
        let matched = execute_spatial_query(
            &doc,
            "table_cell[row=0] matches(\"(Total|Sum) \\\\d+\") contains(\"2026\")",
        )?;
        assert_eq!(matched.result.total_matches, 1);
        assert_eq!(matched.result.matches[0].object.text_snippet, "Total 2026");

        let invalid = execute_spatial_query(&doc, "paragraph matches(\"[unclosed\")");
        assert!(matches!(
            invalid,
            Err(DocsightError::InvalidArgument { .. })
        ));

        let too_nested_pattern = format!(
            "{}a{}",
            "(".repeat(MAX_FIND_REGEX_NEST_LIMIT as usize + 4),
            ")".repeat(MAX_FIND_REGEX_NEST_LIMIT as usize + 4)
        );
        let nested_query = format!("paragraph matches(\"{too_nested_pattern}\")");
        let nested = execute_spatial_query(&doc, &nested_query);
        assert!(matches!(nested, Err(DocsightError::ResourceLimit { .. })));

        let too_big = execute_spatial_query(&doc, "paragraph matches(\"a{1000}{1000}\")");
        assert!(matches!(too_big, Err(DocsightError::ResourceLimit { .. })));
        Ok(())
    }

    #[test]
    fn boolean_combinators_precedence_and_parentheses() -> Result<(), Box<dyn std::error::Error>> {
        let doc = document_with_cells_and_links()?;
        let prec = execute_spatial_query(&doc, "heading OR paragraph AND contains(\"nope\")");
        assert!(prec.is_err());

        let combined = execute_spatial_query(
            &doc,
            "heading OR paragraph contains(\"Quarterly\") AND paragraph",
        )?;
        assert_eq!(combined.result.total_matches, 2);

        let grouped = execute_spatial_query(&doc, "(heading OR table) AND NOT table")?;
        assert_eq!(grouped.result.total_matches, 1);
        assert_eq!(grouped.result.matches[0].object.id.as_str(), "h_revenue");

        let case_insens = execute_spatial_query(&doc, "heading or table and not table")?;
        assert_eq!(case_insens.result.matches, grouped.result.matches);

        let kw_in_quotes =
            execute_spatial_query(&doc, "paragraph contains(\"AND OR NOT\") OR heading")?;
        assert_eq!(kw_in_quotes.result.total_matches, 1);
        assert_eq!(
            kw_in_quotes.result.matches[0].object.id.as_str(),
            "h_revenue"
        );

        let relation_and =
            execute_spatial_query(&doc, "table below(heading) AND table overlaps(watermark)")?;
        assert_eq!(relation_and.result.total_matches, 1);
        assert!(relation_and.result.matches[0].relation.is_some());

        let cell_not = execute_spatial_query(&doc, "table_cell AND NOT table_cell[row=0]")?;
        assert_eq!(cell_not.result.total_matches, 2);
        assert!(
            cell_not
                .result
                .matches
                .iter()
                .all(|m| m.object.text_snippet == "North" || m.object.text_snippet == "420")
        );
        Ok(())
    }

    #[test]
    fn nesting_depth_boundary_enforces_structural_limit() -> Result<(), Box<dyn std::error::Error>>
    {
        let doc = document()?;
        let ok_query = format!(
            "{}heading{}",
            "(".repeat(MAX_DQL_DEPTH),
            ")".repeat(MAX_DQL_DEPTH)
        );
        let ok_result = execute_spatial_query(&doc, &ok_query)?;
        assert_eq!(ok_result.result.total_matches, 1);

        let too_deep = format!(
            "{}heading{}",
            "(".repeat(MAX_DQL_DEPTH + 1),
            ")".repeat(MAX_DQL_DEPTH + 1)
        );
        let err = execute_spatial_query(&doc, &too_deep);
        assert!(matches!(err, Err(DocsightError::ResourceLimit { .. })));

        let not_ok = format!("{}heading", "NOT ".repeat(MAX_DQL_DEPTH));
        assert!(execute_spatial_query(&doc, &not_ok).is_ok());

        let not_too_deep = format!("{}heading", "NOT ".repeat(MAX_DQL_DEPTH + 1));
        assert!(matches!(
            execute_spatial_query(&doc, &not_too_deep),
            Err(DocsightError::ResourceLimit { .. })
        ));
        Ok(())
    }

    #[test]
    fn boolean_algebra_invariants_and_canonical_order() -> Result<(), Box<dyn std::error::Error>> {
        let doc = document_with_cells_and_links()?;
        let left_or = execute_spatial_query(&doc, "heading OR table_cell[row=0]")?;
        let right_or = execute_spatial_query(&doc, "table_cell[row=0] OR heading")?;
        let left_ids: Vec<_> = left_or.result.matches.iter().map(|m| m.object.id).collect();
        let right_ids: Vec<_> = right_or
            .result
            .matches
            .iter()
            .map(|m| m.object.id)
            .collect();
        assert_eq!(left_ids, right_ids);

        let left_and = execute_spatial_query(&doc, "table_cell AND table_cell[col=1]")?;
        let right_and = execute_spatial_query(&doc, "table_cell[col=1] AND table_cell")?;
        assert_eq!(left_and.result.matches, right_and.result.matches);

        let orig = execute_spatial_query(&doc, "table_cell[row=0]")?;
        let double_not = execute_spatial_query(&doc, "NOT NOT table_cell[row=0]")?;
        assert_eq!(orig.result.matches, double_not.result.matches);

        let dedup = execute_spatial_query(&doc, "heading OR heading")?;
        assert_eq!(dedup.result.total_matches, 1);
        Ok(())
    }

    #[test]
    fn page_scope_leading_branch_and_ambiguous_rejection() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut doc = document()?;
        let p2 = block(
            "p_second",
            BlockKind::Paragraph,
            2,
            Rect::new(10.0, 20.0, 100.0, 40.0)?,
            1,
            BlockContent::Paragraph(ParagraphBlock {
                text: "Second page".to_owned(),
                style_id: None,
            }),
        );
        doc.pages.push(Page {
            number: 2,
            width_pt: 120.0,
            height_pt: 120.0,
            rotation: 0,
            user_unit: 1.0,
            block_ids: vec![p2.id],
            section_index: None,
            continued_block_ids: Vec::new(),
            overlays: Vec::new(),
        });
        doc.blocks.push(p2);

        let scoped_all = execute_spatial_query(&doc, "page[1..2] heading OR paragraph")?;
        assert!(scoped_all.result.total_matches >= 3);

        let branches = execute_spatial_query(&doc, "(page[1] heading) OR (page[2] paragraph)")?;
        assert_eq!(branches.result.total_matches, 2);

        let ambiguous = execute_spatial_query(&doc, "page[1] heading OR page[2] paragraph");
        assert!(matches!(
            ambiguous,
            Err(DocsightError::InvalidArgument { .. })
        ));
        Ok(())
    }

    #[test]
    fn tagged_pdf_caption_resolves_and_untagged_pdf_rejects()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut untagged = document()?;
        untagged.format = DocumentFormat::Pdf;
        if let BlockContent::Paragraph(p) = &mut untagged.blocks[4].content {
            p.style_id = None;
        }
        let err = execute_spatial_query(&untagged, "caption");
        assert!(matches!(err, Err(DocsightError::UnsupportedFeature { .. })));

        let mut tagged = untagged;
        tagged.structure_tree.push(StructureNode {
            role: "Document".to_owned(),
            origin: docsight_core::Origin::Structural,
            alt_text: None,
            actual_text: None,
            lang: None,
            page: Some(1),
            mcids: Vec::new(),
            children: vec![
                StructureNode {
                    role: "Caption".to_owned(),
                    origin: docsight_core::Origin::Structural,
                    alt_text: None,
                    actual_text: Some("Figure caption".to_owned()),
                    lang: None,
                    page: Some(1),
                    mcids: vec![1],
                    children: Vec::new(),
                },
                StructureNode {
                    role: "Caption".to_owned(),
                    origin: docsight_core::Origin::Structural,
                    alt_text: Some("Standalone caption".to_owned()),
                    actual_text: None,
                    lang: None,
                    page: Some(1),
                    mcids: vec![2],
                    children: Vec::new(),
                },
            ],
        });
        let found = execute_spatial_query(&tagged, "caption")?;
        assert_eq!(found.result.total_matches, 2);
        assert!(
            found
                .result
                .matches
                .iter()
                .any(|m| m.object.id.as_str() == "p_caption" && m.object.bbox.is_some())
        );
        assert!(
            found
                .result
                .matches
                .iter()
                .any(|m| m.object.text_snippet == "Standalone caption" && m.object.bbox.is_none())
        );
        let nearest = execute_spatial_query(&tagged, "table nearest(caption)")?;
        assert_eq!(nearest.result.total_matches, 1);
        assert_eq!(
            nearest.result.matches[0]
                .relation
                .as_ref()
                .ok_or("missing relation")?
                .anchor
                .as_str(),
            "p_caption"
        );
        assert!(nearest.result.geometry_unavailable_objects >= 1);
        Ok(())
    }

    #[test]
    fn spatial_relations_isolate_fragments_per_page() -> Result<(), Box<dyn std::error::Error>> {
        let mut doc = document()?;
        let p2_heading = block(
            "h_p2",
            BlockKind::Heading,
            2,
            Rect::new(10.0, 10.0, 100.0, 20.0)?,
            1,
            BlockContent::Heading(HeadingBlock {
                level: 1,
                text: "Page Two".to_owned(),
                style_id: None,
            }),
        );
        let p3_table = block(
            "tbl_p3",
            BlockKind::Table,
            3,
            Rect::new(10.0, 50.0, 100.0, 90.0)?,
            1,
            BlockContent::Table(TableBlock {
                rows: 1,
                columns: 1,
                header_rows: 0,
                cells: Vec::new(),
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            }),
        );
        doc.pages.push(Page {
            number: 2,
            width_pt: 120.0,
            height_pt: 120.0,
            rotation: 0,
            user_unit: 1.0,
            block_ids: vec![p2_heading.id],
            section_index: None,
            continued_block_ids: Vec::new(),
            overlays: Vec::new(),
        });
        doc.pages.push(Page {
            number: 3,
            width_pt: 120.0,
            height_pt: 120.0,
            rotation: 0,
            user_unit: 1.0,
            block_ids: vec![p3_table.id],
            section_index: None,
            continued_block_ids: Vec::new(),
            overlays: Vec::new(),
        });
        let tbl_p3_id = p3_table.id;
        doc.blocks.push(p2_heading);
        doc.blocks.push(p3_table);

        let cross_below = execute_spatial_query(&doc, "page[3] table below(heading)")?;
        assert_eq!(cross_below.result.total_matches, 0);

        let cross_dist = execute_spatial_query(
            &doc,
            &format!("page[2] heading distance-to({tbl_p3_id}) < 500pt"),
        )?;
        assert_eq!(cross_dist.result.total_matches, 0);

        let index = SpatialSidecarIndex::build(&doc)?;
        let indexed_below =
            execute_spatial_query_with_index(&doc, "page[3] table below(heading)", &index)?;
        assert_eq!(indexed_below.result.total_matches, 0);
        Ok(())
    }

    #[test]
    fn spatial_index_handles_table_cells_and_hyperlinks() -> Result<(), Box<dyn std::error::Error>>
    {
        let doc = document_with_cells_and_links()?;
        let raw = SpatialSidecarIndex::build(&doc)?.to_bytes()?;
        let index = SpatialSidecarIndex::from_bytes(&raw)?;
        let src: std::sync::Arc<dyn docsight_core::ByteSource> =
            std::sync::Arc::new(docsight_core::MemByteSource::from(raw.as_slice()));
        let reader = SpatialSidecarReader::open(src)?;
        for query in [
            "table_cell inside(table)",
            "paragraph above(hyperlink)",
            "hyperlink below(table)",
            "heading above(table_cell[row=0][col=1])",
            "table_cell[row=0] nearest(table_cell[row=1])",
        ] {
            let expected = execute_spatial_query(&doc, query)?;
            let with_index = execute_spatial_query_with_index(&doc, query, &index)?;
            let with_reader = execute_spatial_query_with_reader(&doc, query, &reader)?;
            assert!(!expected.result.matches.is_empty(), "empty for {query}");
            assert_eq!(with_index, expected, "index mismatch for {query}");
            assert_eq!(with_reader, expected, "reader mismatch for {query}");
        }
        Ok(())
    }

    #[test]
    fn distance_to_supports_table_cells_and_hyperlinks() -> Result<(), Box<dyn std::error::Error>> {
        let doc = document_with_cells_and_links()?;
        let cell_id = match &doc.blocks[2].content {
            BlockContent::Table(table) => table.cells[0].id,
            _ => return Err("missing table".into()),
        };
        let link_id = doc.links[0].id;
        let near_cell =
            execute_spatial_query(&doc, &format!("table_cell distance-to({cell_id}) < 30pt"))?;
        assert!(!near_cell.result.matches.is_empty());
        let near_link =
            execute_spatial_query(&doc, &format!("caption distance-to({link_id}) < 20pt"))?;
        assert_eq!(near_link.result.total_matches, 1);
        Ok(())
    }

    #[test]
    fn unicode_nfd_diacritic_folding_covers_multilingual_text() {
        assert_eq!(normalize_lexical("tiếng việt"), "tieng viet");
        assert_eq!(normalize_lexical("phở bò"), "pho bo");
        assert_eq!(normalize_lexical("đường"), "duong");
        assert_eq!(normalize_lexical("ĐƯỜNG"), "duong");
        assert_eq!(normalize_lexical("ắặễệổộửự"), "aaeeoouu");
        assert_eq!(normalize_lexical("Zażółć gęślą jaźń"), "zazolc gesla jazn");
        assert_eq!(
            normalize_lexical("Příliš žluťoučký kůň"),
            "prilis zlutoucky kun"
        );
        assert_eq!(normalize_lexical("İstanbul ışığı"), "istanbul isigi");
        assert_eq!(normalize_lexical("Atenção coração"), "atencao coracao");
        assert_eq!(normalize_lexical("Édition naïve"), "edition naive");
        assert_eq!(normalize_lexical("Straße Größe"), "strasse grosse");
        assert_eq!(normalize_lexical("cafe\u{0301}"), normalize_lexical("café"));
        assert_eq!(
            normalize_lexical("pho\u{031B}\u{0309} bo\u{0300}"),
            normalize_lexical("phở bò")
        );
        assert_eq!(
            normalize_lexical("a\u{1AB0}\u{1DC0}\u{20D0}\u{FE20}b"),
            "ab"
        );
    }

    #[test]
    fn unicode_nfd_resolve_returns_exact_decomposed_offsets()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut doc = document()?;
        let nfd_text = "Notice: cafe\u{0301} and pho\u{031B}\u{0309} bo\u{0300}";
        doc.blocks[1].content = BlockContent::Paragraph(ParagraphBlock {
            text: nfd_text.to_owned(),
            style_id: None,
        });
        let cafe_res = resolve(&doc, "café", Some(SemanticKind::Paragraph), None)?;
        assert_eq!(cafe_res.status, ResolveStatus::Resolved);
        let cafe_match = cafe_res.candidates[0]
            .matched_range
            .as_ref()
            .ok_or("missing cafe match")?;
        assert_eq!(cafe_match.text, "cafe\u{0301}");
        let sliced_cafe: String = nfd_text
            .chars()
            .skip(cafe_match.start_char)
            .take(cafe_match.end_char - cafe_match.start_char)
            .collect();
        assert_eq!(sliced_cafe, "cafe\u{0301}");

        let pho_res = resolve(&doc, "phở bò", Some(SemanticKind::Paragraph), None)?;
        let pho_match = pho_res.candidates[0]
            .matched_range
            .as_ref()
            .ok_or("missing pho match")?;
        assert_eq!(pho_match.text, "pho\u{031B}\u{0309} bo\u{0300}");
        let sliced_pho: String = nfd_text
            .chars()
            .skip(pho_match.start_char)
            .take(pho_match.end_char - pho_match.start_char)
            .collect();
        assert_eq!(sliced_pho, "pho\u{031B}\u{0309} bo\u{0300}");

        let ascii_cafe_res = resolve(&doc, "cafe", Some(SemanticKind::Paragraph), None)?;
        let ascii_match = ascii_cafe_res.candidates[0]
            .matched_range
            .as_ref()
            .ok_or("missing ascii match")?;
        assert_eq!(ascii_match.text, "cafe\u{0301}");
        Ok(())
    }

    #[test]
    fn candidate_index_unifies_navigation_and_resolve_for_cells_and_links()
    -> Result<(), Box<dyn std::error::Error>> {
        let doc = document_with_cells_and_links()?;
        let cell_res = resolve(&doc, "Total 2026", Some(SemanticKind::TableCell), None)?;
        assert_eq!(cell_res.status, ResolveStatus::Resolved);
        assert_eq!(cell_res.candidates[0].object.kind, SemanticKind::TableCell);

        let link_res = resolve(
            &doc,
            "External Reference",
            Some(SemanticKind::Hyperlink),
            None,
        )?;
        assert_eq!(link_res.status, ResolveStatus::Resolved);
        assert_eq!(link_res.candidates[0].object.kind, SemanticKind::Hyperlink);

        let cell_id = cell_res.candidates[0].object.id;
        let peek = peek_object(&doc, cell_id.as_str(), true)?;
        assert_eq!(peek.scope_pages, vec![1]);
        assert!(peek.objects.iter().any(|entry| {
            entry.object.id == cell_id
                && entry
                    .relationships
                    .iter()
                    .any(|r| r.role == ViewportRole::Target)
        }));

        let focused = focus_object(&doc, "tbl_revenue", true)?;
        assert_eq!(focused.scope_pages, vec![1]);
        let overview_result = overview(&doc)?;
        assert_eq!(overview_result.total_landmarks, 2);
        let ctx = context_neighborhood(&doc, "tbl_revenue", true)?;
        assert_eq!(ctx.scope_pages, vec![1]);
        Ok(())
    }
}
