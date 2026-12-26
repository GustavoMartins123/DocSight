use crate::TextMatch;
use docsight_core::{
    Block, BlockContent, Diagnostic, DocsightError, Document, DocumentObject, ObjectId, Rect,
    TableCell,
};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_FIND_PATTERN_BYTES: usize = 4_096;
pub const MAX_FIND_REGEX_BYTES: usize = 1 << 20;
pub const MAX_FIND_MATCHES: usize = 100_000;
const MAX_FIND_NESTING: usize = 64;
const MATCH_CONTEXT_CHARS: usize = 60;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindMode {
    Literal,
    Regex,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindObjectKind {
    Paragraph,
    Heading,
    ListItem,
    Table,
    Figure,
    Shape,
    Note,
    Unknown,
    TableCell,
    Header,
    Footer,
    Watermark,
    CommentMarker,
    Annotation,
    Hyperlink,
}

#[derive(Clone, Debug)]
pub struct FindRequest {
    pub pattern: String,
    pub mode: FindMode,
    pub ignore_case: bool,
    pub kinds: BTreeSet<FindObjectKind>,
    pub pages: Option<(u32, u32)>,
    pub region: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FindMatch {
    pub object_id: ObjectId,
    pub kind: FindObjectKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_id: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<Rect>,
    pub matched: TextMatch,
    pub context_before: String,
    pub context_after: String,
    pub source: String,
    pub confidence: f32,
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FindResult {
    pub pattern: String,
    pub mode: FindMode,
    pub ignore_case: bool,
    pub total_matches: usize,
    pub searched_objects: usize,
    pub geometry_unavailable_matches: usize,
    pub matches: Vec<FindMatch>,
}

struct FindWarningIndex<'a> {
    by_object: BTreeMap<ObjectId, Vec<&'a str>>,
    by_page: BTreeMap<u32, Vec<&'a str>>,
    global: Vec<&'a str>,
}

impl<'a> FindWarningIndex<'a> {
    fn new(warnings: &'a [Diagnostic]) -> Self {
        let mut by_object: BTreeMap<ObjectId, Vec<&str>> = BTreeMap::new();
        let mut by_page: BTreeMap<u32, Vec<&str>> = BTreeMap::new();
        let mut global = Vec::new();
        for warning in warnings {
            if let Some(object) = &warning.object {
                by_object
                    .entry(object.clone())
                    .or_default()
                    .push(warning.code.as_str());
            } else {
                if warning.page.is_none() {
                    global.push(warning.code.as_str());
                }
                if let Some(page) = warning.page {
                    by_page.entry(page).or_default().push(warning.code.as_str());
                }
            }
        }
        Self {
            by_object,
            by_page,
            global,
        }
    }

    fn codes(&self, object: &DocumentObject<'_>) -> BTreeSet<&'a str> {
        let mut codes = BTreeSet::new();
        if let Some(entries) = self.by_object.get(object.id()) {
            codes.extend(entries.iter().copied());
        }
        if let Some(container) = object.container()
            && let Some(entries) = self.by_object.get(&container.id)
        {
            codes.extend(entries.iter().copied());
        }
        codes.extend(self.global.iter().copied());
        if let Some(page) = object.page()
            && let Some(entries) = self.by_page.get(&page)
        {
            codes.extend(entries.iter().copied());
        }
        codes
    }
}

pub fn find(document: &Document, request: &FindRequest) -> Result<FindResult, DocsightError> {
    if request.pattern.is_empty() {
        return Err(DocsightError::InvalidArgument {
            message: "find pattern must not be empty".to_owned(),
        });
    }
    if request.pattern.len() > MAX_FIND_PATTERN_BYTES {
        return Err(DocsightError::ResourceLimit {
            resource: "find pattern bytes".to_owned(),
            limit: MAX_FIND_PATTERN_BYTES as u64,
        });
    }
    if let (Some(region), None) = (request.region, request.pages) {
        return Err(DocsightError::InvalidArgument {
            message: format!(
                "a find region {region:?} requires a single page selected with --pages"
            ),
        });
    }
    if let (Some(_), Some((start, end))) = (request.region, request.pages)
        && start != end
    {
        return Err(DocsightError::InvalidArgument {
            message: "a find region applies to exactly one page".to_owned(),
        });
    }

    let matcher = build_matcher(request)?;
    let warning_index = FindWarningIndex::new(&document.warnings);
    let mut objects = Vec::new();
    for block in &document.blocks {
        collect_objects(block, None, &mut objects, 0)?;
    }
    for page in &document.pages {
        objects.extend(page.overlays.iter().map(DocumentObject::Overlay));
    }
    objects.extend(document.links.iter().map(DocumentObject::Hyperlink));

    let mut matches = Vec::new();
    let mut searched_objects = 0usize;
    for object in &objects {
        let kind = find_kind(object);
        if !request.kinds.is_empty() && !request.kinds.contains(&kind) {
            continue;
        }
        let fragments = object.fragments();
        if request.pages.is_some()
            && !fragments
                .iter()
                .any(|(page, bbox)| location_selected(request, Some(*page), Some(*bbox)))
        {
            continue;
        }
        searched_objects += 1;
        let text = object.text();
        let diagnostics = object_diagnostics(&warning_index, object);
        for (start_byte, end_byte) in matcher.ranges(&text) {
            if matches.len() >= MAX_FIND_MATCHES {
                return Err(DocsightError::ResourceLimit {
                    resource: "find matches".to_owned(),
                    limit: MAX_FIND_MATCHES as u64,
                });
            }
            let start_char = text[..start_byte].chars().count();
            let (page, bbox) = object.location_at_char(start_char);
            if request.pages.is_some() && !location_selected(request, page, bbox) {
                continue;
            }
            matches.push(FindMatch {
                object_id: object.id().clone(),
                kind,
                container_id: object.container().map(|container| container.id.clone()),
                page,
                bbox,
                matched: TextMatch {
                    start_char,
                    end_char: text[..end_byte].chars().count(),
                    text: text[start_byte..end_byte].to_owned(),
                },
                context_before: tail_chars(&text[..start_byte], MATCH_CONTEXT_CHARS),
                context_after: head_chars(&text[end_byte..], MATCH_CONTEXT_CHARS),
                source: object.source().path.clone(),
                confidence: object.confidence(),
                diagnostics: diagnostics.clone(),
            });
        }
    }

    let geometry_unavailable_matches = matches
        .iter()
        .filter(|found| found.page.is_none() || found.bbox.is_none())
        .count();
    Ok(FindResult {
        pattern: request.pattern.clone(),
        mode: request.mode,
        ignore_case: request.ignore_case,
        total_matches: matches.len(),
        searched_objects,
        geometry_unavailable_matches,
        matches,
    })
}

fn location_selected(request: &FindRequest, page: Option<u32>, bbox: Option<Rect>) -> bool {
    let Some((start, end)) = request.pages else {
        return true;
    };
    let Some(page) = page.filter(|page| *page >= start && *page <= end) else {
        return false;
    };
    match request.region {
        Some(region) => page == start && bbox.is_some_and(|bbox| bbox.intersects(region)),
        None => true,
    }
}

enum Matcher {
    Literal { needle: String, ignore_case: bool },
    Regex(Regex),
}

impl Matcher {
    fn ranges(&self, text: &str) -> Vec<(usize, usize)> {
        match self {
            Self::Regex(regex) => regex
                .find_iter(text)
                .filter(|found| found.start() != found.end())
                .map(|found| (found.start(), found.end()))
                .collect(),
            Self::Literal {
                needle,
                ignore_case: false,
            } => text
                .match_indices(needle.as_str())
                .map(|(start, found)| (start, start + found.len()))
                .collect(),
            Self::Literal {
                needle,
                ignore_case: true,
            } => casefold_ranges(text, needle),
        }
    }
}

fn build_matcher(request: &FindRequest) -> Result<Matcher, DocsightError> {
    match request.mode {
        FindMode::Literal => Ok(Matcher::Literal {
            needle: request.pattern.clone(),
            ignore_case: request.ignore_case,
        }),
        FindMode::Regex => RegexBuilder::new(&request.pattern)
            .case_insensitive(request.ignore_case)
            .size_limit(MAX_FIND_REGEX_BYTES)
            .dfa_size_limit(MAX_FIND_REGEX_BYTES)
            .build()
            .map(Matcher::Regex)
            .map_err(|error| DocsightError::InvalidArgument {
                message: format!("find pattern is not a valid regular expression: {error}"),
            }),
    }
}

fn casefold_ranges(text: &str, needle: &str) -> Vec<(usize, usize)> {
    let folded_needle: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if folded_needle.is_empty() {
        return Vec::new();
    }
    let characters: Vec<(usize, char)> = text.char_indices().collect();
    let mut folded = Vec::new();
    let mut starts = vec![0_usize; characters.len()];
    for (source_index, (_, character)) in characters.iter().enumerate() {
        starts[source_index] = folded.len();
        folded.extend(character.to_lowercase().map(|value| (value, source_index)));
    }
    let mut ranges = Vec::new();
    let mut index = 0_usize;
    while index < characters.len() {
        let start = starts[index];
        let Some(end) = start.checked_add(folded_needle.len()) else {
            break;
        };
        if end <= folded.len()
            && folded[start..end]
                .iter()
                .map(|(value, _)| *value)
                .eq(folded_needle.iter().copied())
        {
            let last_source = folded[end - 1].1;
            let source_end = last_source.saturating_add(1).min(characters.len());
            let start_byte = characters[index].0;
            let end_byte = characters
                .get(source_end)
                .map(|(offset, _)| *offset)
                .unwrap_or(text.len());
            ranges.push((start_byte, end_byte));
            index = source_end;
        } else {
            index += 1;
        }
    }
    ranges
}

fn collect_objects<'a>(
    block: &'a Block,
    anchor: Option<&'a Block>,
    objects: &mut Vec<DocumentObject<'a>>,
    depth: usize,
) -> Result<(), DocsightError> {
    if depth > MAX_FIND_NESTING {
        return Err(DocsightError::ResourceLimit {
            resource: "find nested object depth".to_owned(),
            limit: MAX_FIND_NESTING as u64,
        });
    }
    let BlockContent::Table(table) = &block.content else {
        objects.push(DocumentObject::Block {
            block,
            container: anchor,
        });
        return Ok(());
    };
    let table_anchor = anchor.unwrap_or(block);
    for cell in &table.cells {
        push_cell(table_anchor, cell, objects, depth)?;
    }
    Ok(())
}

fn push_cell<'a>(
    table: &'a Block,
    cell: &'a TableCell,
    objects: &mut Vec<DocumentObject<'a>>,
    depth: usize,
) -> Result<(), DocsightError> {
    if cell.blocks.is_empty() {
        objects.push(DocumentObject::TableCell { table, cell });
        return Ok(());
    }
    let has_nested_table = cell
        .blocks
        .iter()
        .any(|nested| matches!(nested.content, BlockContent::Table(_)));
    if !has_nested_table {
        objects.push(DocumentObject::TableCell { table, cell });
        return Ok(());
    }
    for nested in &cell.blocks {
        collect_objects(nested, Some(table), objects, depth + 1)?;
    }
    Ok(())
}

fn find_kind(object: &DocumentObject<'_>) -> FindObjectKind {
    use docsight_core::{BlockKind, OverlayKind};
    match object {
        DocumentObject::Block { block, .. } => match block.kind {
            BlockKind::Paragraph => FindObjectKind::Paragraph,
            BlockKind::Heading => FindObjectKind::Heading,
            BlockKind::ListItem => FindObjectKind::ListItem,
            BlockKind::Table => FindObjectKind::Table,
            BlockKind::Figure => FindObjectKind::Figure,
            BlockKind::Shape => FindObjectKind::Shape,
            BlockKind::Note => FindObjectKind::Note,
            BlockKind::Unknown => FindObjectKind::Unknown,
        },
        DocumentObject::TableCell { .. } => FindObjectKind::TableCell,
        DocumentObject::Overlay(overlay) => match overlay.kind {
            OverlayKind::Header => FindObjectKind::Header,
            OverlayKind::Footer => FindObjectKind::Footer,
            OverlayKind::Watermark => FindObjectKind::Watermark,
            OverlayKind::CommentMarker => FindObjectKind::CommentMarker,
            OverlayKind::Annotation => FindObjectKind::Annotation,
        },
        DocumentObject::Hyperlink(_) => FindObjectKind::Hyperlink,
    }
}

fn object_diagnostics(
    warning_index: &FindWarningIndex<'_>,
    object: &DocumentObject<'_>,
) -> Vec<String> {
    warning_index
        .codes(object)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

fn tail_chars(text: &str, count: usize) -> String {
    let total = text.chars().count();
    text.chars().skip(total.saturating_sub(count)).collect()
}

fn head_chars(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use docsight_core::{
        BlockKind, CellFormat, DocumentFormat, DocumentMetadata, IrVersion, LayoutFlags,
        ParagraphBlock, ParagraphFormat, SourceSpan, TableBlock, TrackedChanges,
    };

    fn nested_table_document(levels: usize) -> Document {
        let mut current = Block {
            id: ObjectId::from_raw("p_leaf"),
            kind: BlockKind::Paragraph,
            page: None,
            bbox: None,
            z_index: 0,
            reading_order: 1,
            source: SourceSpan::new("leaf"),
            confidence: 1.0,
            flags: LayoutFlags::default(),
            format: ParagraphFormat::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: BlockContent::Paragraph(ParagraphBlock {
                text: "quarterly target".to_owned(),
                style_id: None,
            }),
        };
        for level in 0..levels {
            let cell = TableCell {
                id: ObjectId::from_raw(format!("cell_{level}")),
                row: 0,
                column: 0,
                row_span: 1,
                column_span: 1,
                bbox: None,
                page: None,
                continuations: Vec::new(),
                format: CellFormat::default(),
                text: "quarterly target".to_owned(),
                blocks: vec![current],
                source: SourceSpan::new(format!("cell_{level}")),
            };
            current = Block {
                id: ObjectId::from_raw(format!("tbl_{level}")),
                kind: BlockKind::Table,
                page: None,
                bbox: None,
                z_index: 0,
                reading_order: 1,
                source: SourceSpan::new(format!("tbl_{level}")),
                confidence: 1.0,
                flags: LayoutFlags::default(),
                format: ParagraphFormat::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Table(TableBlock {
                    rows: 1,
                    columns: 1,
                    header_rows: 0,
                    cells: vec![cell],
                    column_widths_pt: None,
                    detector: None,
                }),
            };
        }
        Document {
            version: IrVersion::current(),
            id: "doc_test".to_owned(),
            sha256: "0".repeat(64),
            format: DocumentFormat::Docx,
            size_bytes: 0,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: Vec::new(),
            pages: Vec::new(),
            blocks: vec![current],
            resources: Vec::new(),
            links: Vec::new(),
            comments: Vec::new(),
            tracked_changes: TrackedChanges::default(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn find_rejects_nesting_beyond_limit() {
        let request = FindRequest {
            pattern: "quarterly target".to_owned(),
            mode: FindMode::Literal,
            ignore_case: false,
            kinds: BTreeSet::new(),
            pages: None,
            region: None,
        };
        let within_limit = nested_table_document(MAX_FIND_NESTING + 1);
        assert!(matches!(find(&within_limit, &request), Ok(result) if result.total_matches == 1));

        let too_deep = nested_table_document(MAX_FIND_NESTING + 2);
        assert!(matches!(
            find(&too_deep, &request),
            Err(DocsightError::ResourceLimit { limit: 64, .. })
        ));
    }
}
