use crate::package::{
    DocxArchive, MediaPolicy, contains_encoded_path_syntax, has_forbidden_path_chars,
};
use crate::sections::{
    OpenField, ParsedHeaderFooter, SectionLocation, SectionSpec, build_section, defaulted_section,
    even_and_odd_headers, handle_field_character, stream_section_spec, suppresses_text,
};
use crate::xml_stream::{StartElement, XmlEvent, XmlReader};
use docsight_core::{
    Block, BlockContent, BlockKind, CellBorder, CellFormat, Comment, Diagnostic,
    DiagnosticSeverity, DocsightError, Document, DocumentFormat, DocumentMetadata, DocumentSource,
    FigureBlock, HeadingBlock, Hyperlink, InlineRun, IrVersion, LayoutFlags, ListItemBlock,
    NoteBlock, NoteKind, ObjectId, ParagraphBlock, ParagraphFormat, Resource, ResourceKind,
    RunFormat, Section, ShapeBlock, SourceSpan, Style, TableBlock, TableCell, TextAlignment,
    TrackedChanges, UnknownBlock, validate_canonical,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const DC_NS: &str = "http://purl.org/dc/elements/1.1/";
const EXTENDED_PROPERTIES_NS: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/extended-properties";
const R_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
pub const MAX_STYLE_DEPTH: usize = 64;
pub const MAX_TABLE_DEPTH: usize = 32;

const TWIPS_ROUNDING_TOLERANCE: f64 = 0.001;
const TWIPS_MEASURES: [(&str, &[&str]); 4] = [
    ("spacing", &["before", "after"]),
    (
        "ind",
        &["left", "start", "right", "end", "firstLine", "hanging"],
    ),
    ("pgSz", &["w", "h"]),
    (
        "pgMar",
        &[
            "top", "right", "bottom", "left", "header", "footer", "gutter",
        ],
    ),
];

const KNOWN_PARAGRAPH_CHILDREN: &[&str] = &[
    "pPr",
    "r",
    "hyperlink",
    "bookmarkStart",
    "bookmarkEnd",
    "proofErr",
    "ins",
    "del",
    "moveFrom",
    "moveTo",
    "commentRangeStart",
    "commentRangeEnd",
    "commentReference",
    "fldSimple",
    "sdt",
    "smartTag",
    "oMath",
    "oMathPara",
    "customXml",
];

const KNOWN_RUN_CHILDREN: &[&str] = &[
    "r",
    "rPr",
    "t",
    "tab",
    "br",
    "cr",
    "drawing",
    "pict",
    "footnoteReference",
    "endnoteReference",
    "commentReference",
    "fldChar",
    "instrText",
    "delText",
    "noBreakHyphen",
    "softHyphen",
    "lastRenderedPageBreak",
];

const RUN_CONTAINERS: &[&str] = &[
    "r",
    "hyperlink",
    "ins",
    "del",
    "moveFrom",
    "moveTo",
    "fldSimple",
    "smartTag",
];

#[derive(Clone, Debug, Default)]
struct CellFormatPatch {
    padding: [Option<f32>; 4],
    fill: Option<u32>,
    borders: [Option<Option<CellBorder>>; 6],
}

impl CellFormatPatch {
    fn is_empty(&self) -> bool {
        self.padding.iter().all(Option::is_none)
            && self.fill.is_none()
            && self.borders.iter().all(Option::is_none)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct StyleLayoutFlags {
    page_break_before: Option<bool>,
    keep_with_next: Option<bool>,
    keep_lines: Option<bool>,
    widow_control: Option<bool>,
}

impl StyleLayoutFlags {
    fn apply_child(&mut self, el: &StartElement<'_>) {
        if el.name.namespace.as_deref() != Some(W_NS) {
            return;
        }
        let val = on_off_value(el.attr(W_NS, "val"));
        match el.name.local {
            "pageBreakBefore" => self.page_break_before = Some(val),
            "keepNext" => self.keep_with_next = Some(val),
            "keepLines" => self.keep_lines = Some(val),
            "widowControl" => self.widow_control = Some(val),
            _ => {}
        }
    }

    fn merge(&mut self, source: Self) {
        self.page_break_before = source.page_break_before.or(self.page_break_before);
        self.keep_with_next = source.keep_with_next.or(self.keep_with_next);
        self.keep_lines = source.keep_lines.or(self.keep_lines);
        self.widow_control = source.widow_control.or(self.widow_control);
    }

    fn resolve(self) -> LayoutFlags {
        LayoutFlags {
            page_break_before: self.page_break_before.unwrap_or(false),
            break_after: false,
            keep_with_next: self.keep_with_next.unwrap_or(false),
            keep_lines: self.keep_lines.unwrap_or(false),
            widow_control: self.widow_control.unwrap_or(true),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct NumberingProperties {
    num_id: Option<String>,
    level: Option<u8>,
}

#[derive(Clone, Debug, Default)]
struct StyleDefinition {
    name: Option<String>,
    based_on: Option<String>,
    paragraph_format: ParagraphFormat,
    outline_level: Option<u8>,
    numbering: Option<NumberingProperties>,
    run_format: RunFormat,
    layout_flags: StyleLayoutFlags,
    tc_patch: Option<CellFormatPatch>,
    tbl_patch: Option<CellFormatPatch>,
}

#[derive(Clone, Debug)]
struct ResolvedStyle {
    name: Option<String>,
    based_on: Option<String>,
    paragraph_format: ParagraphFormat,
    layout_flags: StyleLayoutFlags,
    run_format: RunFormat,
    heading_level: Option<u8>,
    numbering: Option<NumberingProperties>,
    cell_format_chain: Vec<CellFormatPatch>,
}

#[derive(Default)]
struct ResolvedStyles {
    map: HashMap<String, ResolvedStyle>,
    order: Vec<String>,
}

impl ResolvedStyles {
    fn get(&self, style_id: &str) -> Option<&ResolvedStyle> {
        self.map.get(style_id)
    }

    fn heading_level(&self, style_id: Option<&str>) -> Option<u8> {
        let id = style_id?;
        match self.map.get(id) {
            Some(style) => style.heading_level,
            None => heading_level_from_label(id),
        }
    }

    fn exported(&self) -> Vec<Style> {
        self.order
            .iter()
            .filter_map(|style_id| {
                let style = self.map.get(style_id)?;
                Some(Style {
                    id: style_id.clone(),
                    name: style.name.clone(),
                    based_on: style.based_on.clone(),
                    font_family: style.run_format.font_family.clone(),
                    font_size_pt: style.run_format.font_size_pt,
                    bold: style.run_format.bold,
                    italic: style.run_format.italic,
                })
            })
            .collect()
    }
}

#[derive(Clone, Debug, Default)]
struct ParagraphDefaults {
    style_id: Option<String>,
    layout_flags: StyleLayoutFlags,
    run_format: RunFormat,
    paragraph_format: ParagraphFormat,
}

#[derive(Clone, Debug, Default)]
struct NumberingLevel {
    format: Option<String>,
    pattern: Option<String>,
    start: u32,
    format_properties: RunFormat,
    paragraph_format: ParagraphFormat,
}

#[derive(Clone, Debug, Default)]
struct NumberingDefinitions {
    numbers: BTreeMap<String, String>,
    levels: BTreeMap<(String, u8), NumberingLevel>,
}

#[derive(Clone, Debug)]
struct ListMarker {
    numbering_id: String,
    format_properties: Option<RunFormat>,
    level: u8,
    format: Option<String>,
    pattern: Option<String>,
    ordered: Option<bool>,
}

#[derive(Default)]
struct ParagraphProps {
    style_id: Option<String>,
    outline_level: Option<u8>,
    numbering: Option<NumberingProperties>,
    paragraph_format: ParagraphFormat,
    layout_flags: StyleLayoutFlags,
}

struct BodyContext<'a> {
    source: &'a DocumentSource,
    rels: &'a BTreeMap<String, (String, String)>,
    media_policy: MediaPolicy,
    media_paths: &'a BTreeSet<String>,
    binary_part_digests: &'a BTreeMap<String, String>,
    binary_part_formats: &'a BTreeMap<String, String>,
    resources: &'a mut Vec<Resource>,
    links: &'a mut Vec<Hyperlink>,
    link_counter: usize,
    figure_index: u32,
    footnote_anchors: BTreeMap<String, String>,
    endnote_anchors: BTreeMap<String, String>,
    comment_anchors: BTreeMap<String, String>,
    warnings: &'a mut Vec<Diagnostic>,
}

struct TableContext<'a> {
    styles: &'a ResolvedStyles,
    defaults: &'a ParagraphDefaults,
    numbering: &'a NumberingDefinitions,
}

struct HeaderFieldState {
    fields: Vec<OpenField>,
    cached_fields: BTreeSet<String>,
    paragraph_texts: Vec<String>,
}

struct HeaderFooterStore<'a> {
    raw_parts: BTreeMap<&'a str, &'a str>,
    cache: BTreeMap<String, Arc<ParsedHeaderFooter>>,
    deferred_warnings: Vec<Diagnostic>,
    source: &'a DocumentSource,
    styles: &'a ResolvedStyles,
    defaults: &'a ParagraphDefaults,
}

impl<'a> HeaderFooterStore<'a> {
    fn resolve(
        &mut self,
        part_name: &str,
    ) -> Result<Option<Arc<ParsedHeaderFooter>>, DocsightError> {
        if let Some(existing) = self.cache.get(part_name) {
            return Ok(Some(Arc::clone(existing)));
        }
        let Some(&xml) = self.raw_parts.get(part_name) else {
            return Ok(None);
        };
        let part_path = format!("/{part_name}");
        let mut warnings = Vec::new();
        let parsed = Arc::new(parse_header_footer_once(
            xml,
            &part_path,
            self.source,
            self.styles,
            self.defaults,
            &mut warnings,
        )?);
        self.deferred_warnings.extend(warnings);
        self.cache.insert(part_name.to_owned(), Arc::clone(&parsed));
        Ok(Some(parsed))
    }
}

pub fn parse_docx(source: &DocumentSource) -> Result<Document, DocsightError> {
    parse_docx_with_media_policy(source, MediaPolicy::HashAndLoad)
}

pub fn parse_docx_with_media_policy(
    source: &DocumentSource,
    media_policy: MediaPolicy,
) -> Result<Document, DocsightError> {
    if source.format() != DocumentFormat::Docx {
        return Err(DocsightError::UnsupportedOperation {
            operation: "DOCX structural parsing".to_owned(),
            format: source.format(),
        });
    }
    let mut archive = DocxArchive::open(source.bytes())?;
    parse_docx_from_archive(source, &mut archive, media_policy)
}

pub fn parse_docx_from_archive(
    source: &DocumentSource,
    archive: &mut DocxArchive<'_>,
    media_policy: MediaPolicy,
) -> Result<Document, DocsightError> {
    if source.format() != DocumentFormat::Docx {
        return Err(DocsightError::UnsupportedOperation {
            operation: "DOCX structural parsing".to_owned(),
            format: source.format(),
        });
    }
    let parts = archive.read_parts(media_policy)?;
    let rels = parse_relationships(parts.rels.as_deref())?;
    let even_and_odd = even_and_odd_headers(parts.settings.as_deref())?;
    let mut rounded_measures = 0_usize;
    let (styles, paragraph_defaults) =
        parse_styles_and_defaults(parts.styles.as_deref(), &mut rounded_measures)?;
    let numbering = parse_numbering(parts.numbering.as_deref())?;

    let mut raw_hf_parts: BTreeMap<&str, &str> = BTreeMap::new();
    for (name, xml) in parts.headers.iter().chain(&parts.footers) {
        raw_hf_parts.insert(name.as_str(), xml.as_str());
    }
    let mut hf_store = HeaderFooterStore {
        raw_parts: raw_hf_parts,
        cache: BTreeMap::new(),
        deferred_warnings: Vec::new(),
        source,
        styles: &styles,
        defaults: &paragraph_defaults,
    };

    let mut blocks = Vec::new();
    let mut sections = Vec::new();
    let mut warnings = Vec::new();
    let mut resources = Vec::new();
    let mut links = Vec::new();
    preserve_inert_parts(
        source,
        &parts.inert_part_digests,
        &mut resources,
        &mut warnings,
    );

    let mut body_ctx = BodyContext {
        source,
        rels: &rels,
        media_policy,
        media_paths: &parts.media_paths,
        binary_part_digests: &parts.binary_part_digests,
        binary_part_formats: &parts.binary_part_formats,
        resources: &mut resources,
        links: &mut links,
        link_counter: 0,
        figure_index: 0,
        footnote_anchors: BTreeMap::new(),
        endnote_anchors: BTreeMap::new(),
        comment_anchors: BTreeMap::new(),
        warnings: &mut warnings,
    };

    let mut reader = XmlReader::new(&parts.document);
    let mut found_body = false;
    let mut body_open = false;
    let mut paragraph_index = 0_u32;
    let mut table_index = 0_u32;
    let mut body_section_index = 0_u32;
    let mut section_start_block = 0_usize;
    let mut unknown_index = 0_u32;
    let mut reading_order = 0_u32;
    let mut insertions = 0_usize;
    let mut deletions = 0_usize;
    let table_ctx = TableContext {
        styles: &styles,
        defaults: &paragraph_defaults,
        numbering: &numbering,
    };

    loop {
        let event = reader.next_event()?;
        if !body_open {
            match event {
                XmlEvent::Start(el) => {
                    rounded_measures += count_element_rounded_measures(&el);
                    if !found_body && el.has_name(W_NS, "body") {
                        found_body = true;
                        body_open = true;
                    }
                }
                XmlEvent::Empty(el) => {
                    rounded_measures += count_element_rounded_measures(&el);
                    if !found_body && el.has_name(W_NS, "body") {
                        found_body = true;
                    }
                }
                XmlEvent::End { .. } | XmlEvent::Text(_) => {}
                XmlEvent::Eof => break,
            }
            continue;
        }

        let (el, is_empty) = match event {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { .. } => {
                body_open = false;
                continue;
            }
            XmlEvent::Text(_) => continue,
            XmlEvent::Eof => break,
        };
        rounded_measures += count_element_rounded_measures(&el);
        count_tracked_change(&el, &mut insertions, &mut deletions);

        if el.has_name(W_NS, "p") {
            paragraph_index = paragraph_index
                .checked_add(1)
                .ok_or_else(block_count_error)?;
            let paragraph_path = format!("/word/document.xml::body/p[{paragraph_index}]");
            let streamed = stream_paragraph(
                &mut reader,
                is_empty,
                &paragraph_path,
                source,
                &styles,
                &paragraph_defaults,
                &numbering,
                &mut reading_order,
                Some(&mut body_ctx),
                &mut rounded_measures,
                &mut insertions,
                &mut deletions,
            )?;
            body_ctx.warnings.extend(streamed.warnings);
            blocks.extend(streamed.blocks);
            if let Some(spec) = streamed.section_spec {
                let source_path = format!("{paragraph_path}/pPr/sectPr");
                push_section(
                    spec,
                    &source_path,
                    &blocks,
                    &mut section_start_block,
                    &mut sections,
                    source,
                    &rels,
                    even_and_odd,
                    &mut hf_store,
                    body_ctx.warnings,
                )?;
            }
        } else if el.has_name(W_NS, "tbl") {
            table_index = table_index.checked_add(1).ok_or_else(block_count_error)?;
            reading_order = reading_order.checked_add(1).ok_or_else(block_count_error)?;
            let source_path = format!("/word/document.xml::body/tbl[{table_index}]");
            let (id, table_block, span) = stream_table_at(
                &mut reader,
                is_empty,
                source_path,
                source,
                0,
                &table_ctx,
                None,
                body_ctx.warnings,
                &mut rounded_measures,
                &mut insertions,
                &mut deletions,
            )?;
            blocks.push(Block {
                id,
                kind: BlockKind::Table,
                page: None,
                bbox: None,
                z_index: 0,
                reading_order,
                source: span,
                confidence: 1.0,
                flags: LayoutFlags::default(),
                format: Default::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Table(table_block),
            });
        } else if el.has_name(W_NS, "sectPr") {
            body_section_index = body_section_index
                .checked_add(1)
                .ok_or_else(block_count_error)?;
            let spec = if is_empty {
                SectionSpec::default()
            } else {
                stream_section_spec(&mut reader, &mut rounded_measures)?
            };
            let source_path = format!("/word/document.xml::body/sectPr[{body_section_index}]");
            push_section(
                spec,
                &source_path,
                &blocks,
                &mut section_start_block,
                &mut sections,
                source,
                &rels,
                even_and_odd,
                &mut hf_store,
                body_ctx.warnings,
            )?;
        } else {
            unknown_index = unknown_index.checked_add(1).ok_or_else(block_count_error)?;
            reading_order = reading_order.checked_add(1).ok_or_else(block_count_error)?;
            let raw_tag = el.name.local.to_owned();
            let child_names = if is_empty {
                BTreeSet::new()
            } else {
                stream_unknown_children(
                    &mut reader,
                    &mut rounded_measures,
                    &mut insertions,
                    &mut deletions,
                )?
            };
            blocks.push(build_unknown_body_element(
                raw_tag,
                child_names,
                unknown_index,
                source,
                reading_order,
                body_ctx.warnings,
            ));
        }
    }

    if !found_body {
        return Err(DocsightError::MalformedDocument {
            message: "word/document.xml has no w:body".to_owned(),
        });
    }

    let footnote_anchors = std::mem::take(&mut body_ctx.footnote_anchors);
    let endnote_anchors = std::mem::take(&mut body_ctx.endnote_anchors);
    let comment_anchors = std::mem::take(&mut body_ctx.comment_anchors);

    if rounded_measures > 0 {
        warnings.push(Diagnostic::warning(
            "DOCX_MEASURE_ROUNDED",
            format!(
                "{rounded_measures} length measures are written as decimals within {TWIPS_ROUNDING_TOLERANCE} of a whole number of twentieths of a point"
            ),
            "each measure was read as the nearest whole number of twentieths of a point",
        ));
    }

    if sections.is_empty() || section_start_block < blocks.len() {
        warnings.push(Diagnostic::warning(
            "DOCX_SECTION_DEFAULTED",
            "document.xml does not end with a sectPr; a default final section was synthesized"
                .to_owned(),
            "page geometry of the final section falls back to Letter 612x792 pt with 72 pt margins and no headers or footers",
        ));
        let index = next_section_index(&sections)?;
        let source_path = format!(
            "/word/document.xml::body/sectPr[{}]",
            body_section_index
                .checked_add(1)
                .ok_or_else(block_count_error)?
        );
        sections.push(defaulted_section(
            source,
            index,
            &source_path,
            section_last_block(&blocks, section_start_block),
            even_and_odd,
        ));
    }

    blocks.extend(parse_notes(
        parts.footnotes.as_deref(),
        source,
        "footnote",
        NoteKind::Footnote,
        &mut reading_order,
        &footnote_anchors,
    )?);
    blocks.extend(parse_notes(
        parts.endnotes.as_deref(),
        source,
        "endnote",
        NoteKind::Endnote,
        &mut reading_order,
        &endnote_anchors,
    )?);

    let comments = parse_comments(parts.comments.as_deref(), source, &comment_anchors)?;
    let tracked_changes = TrackedChanges {
        insertions,
        deletions,
    };

    warnings.append(&mut hf_store.deferred_warnings);
    realize_numbering(&mut blocks, &numbering, &mut BTreeMap::new())?;
    let converted_styles = styles.exported();

    let document = Document {
        version: IrVersion::current(),
        id: source.id(),
        sha256: source.sha256().to_owned(),
        format: DocumentFormat::Docx,
        size_bytes: source.size_bytes(),
        metadata: document_metadata(
            parts.core_properties.as_deref(),
            parts.extended_properties.as_deref(),
        )?,
        styles: converted_styles,
        sections,
        pages: Vec::new(),
        blocks,
        resources,
        links,
        comments,
        tracked_changes,
        warnings,
    };
    validate_canonical(&document)?;
    Ok(document)
}

fn count_tracked_change(el: &StartElement<'_>, insertions: &mut usize, deletions: &mut usize) {
    if el.name.namespace.as_deref() == Some(W_NS) {
        if el.name.local == "ins" {
            *insertions += 1;
        } else if el.name.local == "del" {
            *deletions += 1;
        }
    }
}

fn stream_unknown_children(
    reader: &mut XmlReader<'_>,
    rounded_measures: &mut usize,
    insertions: &mut usize,
    deletions: &mut usize,
) -> Result<BTreeSet<String>, DocsightError> {
    let mut child_names = BTreeSet::new();
    let mut depth = 1_usize;
    loop {
        let (el, is_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { .. } => {
                depth -= 1;
                if depth == 0 {
                    return Ok(child_names);
                }
                continue;
            }
            XmlEvent::Text(_) => continue,
            XmlEvent::Eof => {
                return Err(DocsightError::MalformedDocument {
                    message: "invalid OOXML: unclosed body element".to_owned(),
                });
            }
        };
        *rounded_measures += count_element_rounded_measures(&el);
        count_tracked_change(&el, insertions, deletions);
        if depth == 1 {
            child_names.insert(el.name.local.to_owned());
        }
        if !is_empty {
            depth += 1;
        }
    }
}

fn document_metadata(
    core_xml: Option<&str>,
    extended_xml: Option<&str>,
) -> Result<DocumentMetadata, DocsightError> {
    let mut metadata = DocumentMetadata::default();
    if let Some(xml) = core_xml {
        let mut reader = XmlReader::new(xml);
        let mut depth = 0_usize;
        let mut active: Option<&'static str> = None;
        let mut text = String::new();
        loop {
            match reader.next_event()? {
                XmlEvent::Start(el) => {
                    depth += 1;
                    if depth == 2 && el.name.namespace.as_deref() == Some(DC_NS) {
                        active = match el.name.local {
                            "title" => Some("title"),
                            "creator" => Some("creator"),
                            "subject" => Some("subject"),
                            _ => None,
                        };
                        text.clear();
                    }
                }
                XmlEvent::Empty(_) => {}
                XmlEvent::Text(chunk) => {
                    if active.is_some() && depth == 2 {
                        text.push_str(&chunk);
                    }
                }
                XmlEvent::End { .. } => {
                    if depth == 2
                        && let Some(field) = active.take()
                    {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            match field {
                                "title" => metadata.title = Some(trimmed.to_owned()),
                                "creator" => metadata.author = Some(trimmed.to_owned()),
                                "subject" => metadata.subject = Some(trimmed.to_owned()),
                                _ => {}
                            }
                        }
                    }
                    depth = depth.saturating_sub(1);
                }
                XmlEvent::Eof => break,
            }
        }
    }
    if let Some(xml) = extended_xml {
        let mut reader = XmlReader::new(xml);
        let mut depth = 0_usize;
        let mut in_app = false;
        let mut text = String::new();
        loop {
            match reader.next_event()? {
                XmlEvent::Start(el) => {
                    depth += 1;
                    if depth == 2 && el.has_name(EXTENDED_PROPERTIES_NS, "Application") {
                        in_app = true;
                        text.clear();
                    }
                }
                XmlEvent::Empty(_) => {}
                XmlEvent::Text(chunk) => {
                    if in_app && depth == 2 {
                        text.push_str(&chunk);
                    }
                }
                XmlEvent::End { .. } => {
                    if depth == 2 && in_app {
                        in_app = false;
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            metadata.producer = Some(trimmed.to_owned());
                        }
                    }
                    depth = depth.saturating_sub(1);
                }
                XmlEvent::Eof => break,
            }
        }
    }
    Ok(metadata)
}

fn preserve_inert_parts(
    source: &DocumentSource,
    inert_part_digests: &BTreeMap<String, String>,
    resources: &mut Vec<Resource>,
    warnings: &mut Vec<Diagnostic>,
) {
    for (path, digest) in inert_part_digests {
        let id = source.object_id("res", path);
        let lower = path.to_ascii_lowercase();
        let code = if lower.starts_with("word/embeddings/") {
            "DOCX_EMBEDDED_OBJECT_INERT"
        } else {
            "DOCX_ACTIVE_CONTENT_INERT"
        };
        resources.push(Resource {
            id: id.clone(),
            kind: ResourceKind::EmbeddedObject,
            name: path.clone(),
            target: path.clone(),
            mime_type: None,
            content_sha256: Some(digest.clone()),
        });
        warnings.push(Diagnostic {
            code: code.to_owned(),
            severity: DiagnosticSeverity::Warning,
            message: format!("embedded part {path} was preserved as inert content"),
            effect: "the content was not executed or semantically interpreted; only its digest is available"
                .to_owned(),
            object: Some(id),
            page: None,
            occurrences: None,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn push_section(
    spec: SectionSpec,
    source_path: &str,
    blocks: &[Block],
    section_start_block: &mut usize,
    sections: &mut Vec<Section>,
    source: &DocumentSource,
    rels: &BTreeMap<String, (String, String)>,
    even_and_odd: bool,
    hf_store: &mut HeaderFooterStore<'_>,
    warnings: &mut Vec<Diagnostic>,
) -> Result<(), DocsightError> {
    let location = SectionLocation {
        index: next_section_index(sections)?,
        source_path,
        last_block_id: section_last_block(blocks, *section_start_block),
    };
    let section = build_section(
        spec,
        location,
        sections.last(),
        source,
        rels,
        even_and_odd,
        &mut |part_name| hf_store.resolve(part_name),
        warnings,
    )?;
    sections.push(section);
    *section_start_block = blocks.len();
    Ok(())
}

fn next_section_index(sections: &[Section]) -> Result<u32, DocsightError> {
    u32::try_from(sections.len())
        .ok()
        .and_then(|count| count.checked_add(1))
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "DOCX section count".to_owned(),
            limit: u64::from(u32::MAX),
        })
}

fn section_last_block(blocks: &[Block], section_start_block: usize) -> Option<ObjectId> {
    blocks
        .get(section_start_block..)
        .and_then(<[Block]>::last)
        .map(|block| block.id.clone())
}

pub(crate) fn normalize_internal_target(source_dir: &str, target: &str) -> Option<String> {
    if target.is_empty()
        || target.contains("://")
        || has_forbidden_path_chars(target)
        || contains_encoded_path_syntax(target)
        || (!source_dir.is_empty()
            && (has_forbidden_path_chars(source_dir) || contains_encoded_path_syntax(source_dir)))
    {
        return None;
    }
    let mut segments: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        source_dir
            .trim_matches('/')
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect()
    };
    for segment in target.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        return None;
    }
    Some(segments.join("/"))
}

fn parse_relationships(
    xml_opt: Option<&str>,
) -> Result<BTreeMap<String, (String, String)>, DocsightError> {
    let mut map = BTreeMap::new();
    let Some(xml) = xml_opt else {
        return Ok(map);
    };
    let mut reader = XmlReader::new(xml);
    loop {
        let el = match reader.next_event()? {
            XmlEvent::Start(el) | XmlEvent::Empty(el) => el,
            XmlEvent::End { .. } | XmlEvent::Text(_) => continue,
            XmlEvent::Eof => return Ok(map),
        };
        if el.name.local != "Relationship" {
            continue;
        }
        let id = el
            .attr_local("Id")
            .ok_or_else(|| DocsightError::MalformedDocument {
                message: "relationship has no Id".to_owned(),
            })?;
        let target = el
            .attr_local("Target")
            .ok_or_else(|| DocsightError::MalformedDocument {
                message: format!("relationship {id} has no Target"),
            })?;
        let rel_type = el
            .attr_local("Type")
            .ok_or_else(|| DocsightError::MalformedDocument {
                message: format!("relationship {id} has no Type"),
            })?;
        if target.is_empty() {
            return Err(DocsightError::MalformedDocument {
                message: format!("relationship {id} has an empty Target"),
            });
        }
        let looks_external = target.contains("://") || target.starts_with("mailto:");
        match el.attr_local("TargetMode") {
            Some("External") => {
                if target.chars().any(char::is_control) {
                    return Err(DocsightError::MalformedDocument {
                        message: format!("relationship {id} has control characters in Target"),
                    });
                }
            }
            None if !looks_external && normalize_internal_target("word", target).is_some() => {}
            None if !looks_external => {
                return Err(DocsightError::MalformedDocument {
                    message: format!("relationship {id} has an invalid internal target"),
                });
            }
            None => {
                return Err(DocsightError::MalformedDocument {
                    message: format!("relationship {id} has an external target without TargetMode"),
                });
            }
            Some(mode) => {
                return Err(DocsightError::MalformedDocument {
                    message: format!("relationship {id} has unsupported TargetMode {mode}"),
                });
            }
        }
        if map
            .insert(id.to_owned(), (rel_type.to_owned(), target.to_owned()))
            .is_some()
        {
            return Err(DocsightError::MalformedDocument {
                message: format!("duplicate relationship Id: {id}"),
            });
        }
    }
}

#[derive(Default)]
struct DrawingFacts {
    alt_text: Option<String>,
    embed: Option<String>,
    shape_type: Option<String>,
    width: Option<String>,
    height: Option<String>,
}

impl DrawingFacts {
    fn observe(&mut self, el: &StartElement<'_>) {
        match el.name.local {
            "docPr" if self.alt_text.is_none() => {
                self.alt_text = el
                    .attr_local("descr")
                    .or_else(|| el.attr_local("title"))
                    .or_else(|| el.attr_local("name"))
                    .map(str::to_owned);
            }
            "blip" if self.embed.is_none() => {
                self.embed = el.attr(R_NS, "embed").map(str::to_owned);
            }
            "prstGeom" if self.shape_type.is_none() => {
                self.shape_type = el.attr_local("prst").map(str::to_owned);
            }
            "extent" if self.width.is_none() && self.height.is_none() => {
                self.width = el.attr_local("cx").map(str::to_owned);
                self.height = el.attr_local("cy").map(str::to_owned);
            }
            _ => {}
        }
    }
}

fn finalize_figures(
    drawings: Vec<DrawingFacts>,
    body_ctx: &mut BodyContext<'_>,
    reading_order: &mut u32,
) -> Result<Vec<Block>, DocsightError> {
    let mut figures = Vec::with_capacity(drawings.len());
    for facts in drawings {
        body_ctx.figure_index = body_ctx
            .figure_index
            .checked_add(1)
            .ok_or_else(block_count_error)?;
        *reading_order = reading_order.checked_add(1).ok_or_else(block_count_error)?;
        let figure_index = body_ctx.figure_index;
        let mut width_pt = None;
        let mut height_pt = None;
        let alt_text = facts.alt_text;
        let mut resource_id = None;
        let embedded_image = facts.embed.is_some();

        if !embedded_image && facts.shape_type.as_deref() == Some("line") {
            let source_path = format!("/word/document.xml::shape[{figure_index}]");
            let shape_id = body_ctx.source.object_id("shape", &source_path);
            body_ctx.warnings.push(Diagnostic {
                code: "DOCX_SHAPE_VISUAL_OMITTED".to_owned(),
                severity: DiagnosticSeverity::Warning,
                message: format!("DrawingML line {shape_id} is preserved without visual projection"),
                effect: "the line's floating position, extent, stroke, and pixels are not reproduced; its structural identity remains available as a shape".to_owned(),
                object: Some(shape_id.clone()),
                page: None,
                occurrences: None,
            });
            figures.push(Block {
                id: shape_id,
                kind: BlockKind::Shape,
                page: None,
                bbox: None,
                z_index: 0,
                reading_order: *reading_order,
                source: SourceSpan::new(&source_path),
                confidence: 1.0,
                flags: LayoutFlags::default(),
                format: Default::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Shape(ShapeBlock {
                    shape_type: "line".to_owned(),
                    label: alt_text,
                }),
            });
            continue;
        }
        if let Some(cx) = facts.width.as_deref() {
            width_pt = Some(emu_to_points(cx, "figure width")?);
        }
        if let Some(cy) = facts.height.as_deref() {
            height_pt = Some(emu_to_points(cy, "figure height")?);
        }
        if let Some(embed) = facts.embed.as_deref() {
            let unresolved = |reason: String, object: ObjectId| {
                Diagnostic {
                code: "DOCX_IMAGE_UNRESOLVED".to_owned(),
                severity: DiagnosticSeverity::Warning,
                message: format!("image relationship {embed} is unresolved: {reason}"),
                effect: "text and structure remain exact; the figure is a placeholder without image pixels"
                    .to_owned(),
                object: Some(object),
                page: None,
                occurrences: None,
            }
            };
            let push_unresolved = |body_ctx: &mut BodyContext<'_>,
                                   figures: &mut Vec<Block>,
                                   reason: String,
                                   order: u32| {
                let source_path = format!("/word/document.xml::figure[{figure_index}]");
                let figure_id = body_ctx.source.object_id("fig", &source_path);
                body_ctx
                    .warnings
                    .push(unresolved(reason, figure_id.clone()));
                figures.push(Block {
                    id: figure_id,
                    kind: BlockKind::Figure,
                    page: None,
                    bbox: None,
                    z_index: 0,
                    reading_order: order,
                    source: SourceSpan::new(&source_path),
                    confidence: 1.0,
                    flags: LayoutFlags::default(),
                    format: Default::default(),
                    continuations: Vec::new(),
                    inline_runs: Vec::new(),
                    content: BlockContent::Figure(FigureBlock {
                        alt_text: alt_text.clone(),
                        caption: None,
                        resource_id: Some(embed.to_owned()),
                        width_pt,
                        height_pt,
                    }),
                });
            };
            let Some((relationship_type, target)) = body_ctx.rels.get(embed) else {
                push_unresolved(
                    body_ctx,
                    &mut figures,
                    format!("drawing references missing relationship {embed}"),
                    *reading_order,
                );
                continue;
            };
            if !relationship_type.ends_with("/image") {
                push_unresolved(
                    body_ctx,
                    &mut figures,
                    format!("drawing relationship {embed} is not an image"),
                    *reading_order,
                );
                continue;
            }
            let Some(normalized_target) = normalize_internal_target("word", target) else {
                push_unresolved(
                    body_ctx,
                    &mut figures,
                    format!("invalid internal image relationship target: {target}"),
                    *reading_order,
                );
                continue;
            };
            let resource_target = normalized_target.as_str();
            let content_sha256 = match body_ctx.media_policy {
                MediaPolicy::HashAndLoad => {
                    let Some(digest) = body_ctx.binary_part_digests.get(resource_target).cloned()
                    else {
                        push_unresolved(
                            body_ctx,
                            &mut figures,
                            format!(
                                "image relationship {embed} targets missing part {resource_target}"
                            ),
                            *reading_order,
                        );
                        continue;
                    };
                    Some(digest)
                }
                MediaPolicy::Skip | MediaPolicy::MetadataOnly => {
                    if !body_ctx.media_paths.contains(resource_target) {
                        push_unresolved(
                            body_ctx,
                            &mut figures,
                            format!(
                                "image relationship {embed} targets missing part {resource_target}"
                            ),
                            *reading_order,
                        );
                        continue;
                    }
                    None
                }
            };
            let res_id = body_ctx.source.object_id("res", resource_target);
            if !body_ctx.resources.iter().any(|r| r.id == res_id) {
                body_ctx.resources.push(Resource {
                    id: res_id,
                    kind: ResourceKind::Image,
                    name: embed.to_owned(),
                    target: resource_target.to_owned(),
                    mime_type: guess_mime_type(target),
                    content_sha256,
                });
            }
            resource_id = Some(embed.to_owned());
        }

        let source_path = format!("/word/document.xml::figure[{figure_index}]");
        figures.push(Block {
            id: body_ctx.source.object_id("fig", &source_path),
            kind: BlockKind::Figure,
            page: None,
            bbox: None,
            z_index: 0,
            reading_order: *reading_order,
            source: SourceSpan::new(&source_path),
            confidence: 1.0,
            flags: LayoutFlags::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: BlockContent::Figure(FigureBlock {
                alt_text,
                caption: None,
                resource_id,
                width_pt,
                height_pt,
            }),
        });
    }
    if body_ctx.media_policy == MediaPolicy::HashAndLoad {
        figure_warnings(
            figures.iter(),
            body_ctx.resources,
            body_ctx.binary_part_formats,
            body_ctx.warnings,
        );
    }
    Ok(figures)
}

fn emu_to_points(value: &str, field: &str) -> Result<f32, DocsightError> {
    let emu = value
        .parse::<u32>()
        .map_err(|_| DocsightError::MalformedDocument {
            message: format!("{field} is not a supported positive EMU value: {value}"),
        })?;
    if emu == 0 {
        return Err(DocsightError::MalformedDocument {
            message: format!("{field} must be positive"),
        });
    }
    Ok(emu as f32 / 12_700.0)
}

fn figure_warnings<'a>(
    figures: impl Iterator<Item = &'a Block>,
    resources: &[Resource],
    formats: &BTreeMap<String, String>,
    warnings: &mut Vec<Diagnostic>,
) {
    for figure in figures {
        let BlockContent::Figure(content) = &figure.content else {
            continue;
        };
        let target = content.resource_id.as_deref().and_then(|id| {
            resources
                .iter()
                .find(|resource| resource.name == id)
                .map(|resource| resource.target.as_str())
        });
        let format = target
            .and_then(|target| formats.get(target))
            .map(String::as_str)
            .unwrap_or("unknown");
        if matches!(format, "png" | "jpeg") {
            continue;
        }
        warnings.push(Diagnostic {
            code: "DOCX_IMAGE_RASTER_UNAVAILABLE".to_owned(),
            severity: DiagnosticSeverity::Warning,
            message: format!(
                "embedded {format} image for figure {} cannot be rasterized by the selected image decoder",
                figure.id
            ),
            effect: "rendering this figure fails explicitly; no replacement pixels are produced"
                .to_owned(),
            object: Some(figure.id.clone()),
            page: None,
            occurrences: None,
        });
    }
}

fn guess_mime_type(path: &str) -> Option<String> {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".png") {
        Some("image/png".to_owned())
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        Some("image/jpeg".to_owned())
    } else if lower.ends_with(".svg") {
        Some("image/svg+xml".to_owned())
    } else if lower.ends_with(".emf") {
        Some("image/x-emf".to_owned())
    } else if lower.ends_with(".wmf") {
        Some("image/x-wmf".to_owned())
    } else {
        None
    }
}

fn parse_notes(
    xml_opt: Option<&str>,
    source: &DocumentSource,
    tag_name: &str,
    note_kind: NoteKind,
    reading_order: &mut u32,
    note_anchors: &BTreeMap<String, String>,
) -> Result<Vec<Block>, DocsightError> {
    let mut blocks = Vec::new();
    let Some(xml) = xml_opt else {
        return Ok(blocks);
    };
    let mut reader = XmlReader::new(xml);
    let mut note_depth = 0_usize;
    let mut note_id: Option<String> = None;
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current_p: Option<String> = None;
    let mut del_depth = 0_usize;
    let mut fld_skip_depth = 0_usize;
    let mut in_t = false;
    loop {
        let (el, is_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::Text(chunk) => {
                if in_t
                    && del_depth == 0
                    && fld_skip_depth == 0
                    && let Some(p) = current_p.as_mut()
                {
                    p.push_str(&chunk);
                }
                continue;
            }
            XmlEvent::End { name, .. } => {
                if note_depth > 0 {
                    if name.has_name(W_NS, "t") {
                        in_t = false;
                    }
                    if name.has_name(W_NS, "del") {
                        del_depth = del_depth.saturating_sub(1);
                    }
                    if fld_skip_depth > 0 && name.local == "fldSimple" {
                        fld_skip_depth -= 1;
                    }
                    if note_depth == 2
                        && name.has_name(W_NS, "p")
                        && let Some(text) = current_p.take()
                    {
                        paragraphs.push(text);
                    }
                    if note_depth == 1
                        && name.has_name(W_NS, tag_name)
                        && let Some(id) = note_id.take()
                    {
                        push_note(
                            &mut blocks,
                            source,
                            tag_name,
                            note_kind,
                            reading_order,
                            note_anchors,
                            &id,
                            &paragraphs,
                        );
                        paragraphs.clear();
                    }
                    note_depth -= 1;
                }
                continue;
            }
            XmlEvent::Eof => return Ok(blocks),
        };

        if note_depth == 0 {
            if el.has_name(W_NS, tag_name) {
                let id = el
                    .attr_ns_or_local(W_NS, "id")
                    .filter(|id| *id != "-1" && *id != "0")
                    .map(str::to_owned);
                if is_empty {
                    if let Some(id) = id {
                        push_note(
                            &mut blocks,
                            source,
                            tag_name,
                            note_kind,
                            reading_order,
                            note_anchors,
                            &id,
                            &[],
                        );
                    }
                } else {
                    note_depth = 1;
                    note_id = id;
                    paragraphs.clear();
                    current_p = None;
                    del_depth = 0;
                    fld_skip_depth = 0;
                    in_t = false;
                }
            }
            continue;
        }

        if note_depth == 1 && el.has_name(W_NS, "p") {
            if is_empty {
                paragraphs.push(String::new());
            } else {
                note_depth = 2;
                current_p = Some(String::new());
            }
            continue;
        }

        if current_p.is_some() {
            let enters_del = el.has_name(W_NS, "del");
            let enters_fld =
                el.name.local == "fldSimple" && simple_field_placeholder(&el).is_some();
            if del_depth == 0 && fld_skip_depth == 0 {
                if el.name.local == "fldSimple" {
                    if let Some(placeholder) = simple_field_placeholder(&el)
                        && let Some(p) = current_p.as_mut()
                    {
                        p.push_str(placeholder);
                    }
                } else if el.has_name(W_NS, "t") && !is_empty {
                    in_t = true;
                } else if el.has_name(W_NS, "tab") {
                    if let Some(p) = current_p.as_mut() {
                        p.push('\t');
                    }
                } else if el.has_name(W_NS, "noBreakHyphen") {
                    if let Some(p) = current_p.as_mut() {
                        p.push('\u{2011}');
                    }
                } else if el.has_name(W_NS, "softHyphen") {
                    if let Some(p) = current_p.as_mut() {
                        p.push('\u{00AD}');
                    }
                } else if (el.has_name(W_NS, "br") || el.has_name(W_NS, "cr"))
                    && let Some(p) = current_p.as_mut()
                {
                    p.push('\n');
                }
            }
            if !is_empty {
                if enters_del {
                    del_depth += 1;
                }
                if enters_fld || (fld_skip_depth > 0 && el.name.local == "fldSimple") {
                    fld_skip_depth += 1;
                }
            }
        }
        if !is_empty {
            note_depth += 1;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_note(
    blocks: &mut Vec<Block>,
    source: &DocumentSource,
    tag_name: &str,
    note_kind: NoteKind,
    reading_order: &mut u32,
    note_anchors: &BTreeMap<String, String>,
    id: &str,
    paragraphs: &[String],
) {
    let text = paragraphs.join("\n");
    if text.trim().is_empty() {
        return;
    }
    *reading_order += 1;
    let prefix = match note_kind {
        NoteKind::Footnote => "fn",
        NoteKind::Endnote => "en",
    };
    let source_path = format!("/word/{tag_name}s.xml::{tag_name}[{id}]");
    let anchor_path = note_anchors.get(id).cloned();
    blocks.push(Block {
        id: source.object_id(prefix, &source_path),
        kind: BlockKind::Note,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: *reading_order,
        source: SourceSpan::new(source_path),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: Default::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Note(NoteBlock {
            kind: note_kind,
            note_id: id.to_owned(),
            text,
            anchor_path,
        }),
    });
}

fn parse_comments(
    xml_opt: Option<&str>,
    source: &DocumentSource,
    comment_anchors: &BTreeMap<String, String>,
) -> Result<Vec<Comment>, DocsightError> {
    let mut comments = Vec::new();
    let Some(xml) = xml_opt else {
        return Ok(comments);
    };
    let mut reader = XmlReader::new(xml);
    let mut depth = 0_usize;
    let mut current_meta: Option<(String, Option<String>, Option<String>)> = None;
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current_p: Option<String> = None;
    let mut del_depth = 0_usize;
    let mut fld_skip_depth = 0_usize;
    let mut in_t = false;
    loop {
        let (el, is_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::Text(chunk) => {
                if in_t
                    && del_depth == 0
                    && fld_skip_depth == 0
                    && let Some(p) = current_p.as_mut()
                {
                    p.push_str(&chunk);
                }
                continue;
            }
            XmlEvent::End { name, .. } => {
                if depth > 0 {
                    if name.has_name(W_NS, "t") {
                        in_t = false;
                    }
                    if name.has_name(W_NS, "del") {
                        del_depth = del_depth.saturating_sub(1);
                    }
                    if fld_skip_depth > 0 && name.local == "fldSimple" {
                        fld_skip_depth -= 1;
                    }
                    if depth == 2
                        && name.has_name(W_NS, "p")
                        && let Some(text) = current_p.take()
                    {
                        paragraphs.push(text);
                    }
                    if depth == 1
                        && name.has_name(W_NS, "comment")
                        && let Some((id, author, date)) = current_meta.take()
                    {
                        let source_path = format!("/word/comments.xml::comment[{id}]");
                        comments.push(Comment {
                            id: source.object_id("cmt", &source_path),
                            author,
                            date,
                            text: paragraphs.join("\n"),
                            page: None,
                            anchor_path: comment_anchors.get(&id).cloned(),
                            source: SourceSpan::new(source_path),
                        });
                        paragraphs.clear();
                    }
                    depth -= 1;
                }
                continue;
            }
            XmlEvent::Eof => return Ok(comments),
        };

        if depth == 0 {
            if el.has_name(W_NS, "comment") {
                let meta = el.attr_ns_or_local(W_NS, "id").map(|id| {
                    (
                        id.to_owned(),
                        el.attr_ns_or_local(W_NS, "author").map(str::to_owned),
                        el.attr_ns_or_local(W_NS, "date").map(str::to_owned),
                    )
                });
                if is_empty {
                    if let Some((id, author, date)) = meta {
                        let source_path = format!("/word/comments.xml::comment[{id}]");
                        comments.push(Comment {
                            id: source.object_id("cmt", &source_path),
                            author,
                            date,
                            text: String::new(),
                            page: None,
                            anchor_path: comment_anchors.get(&id).cloned(),
                            source: SourceSpan::new(source_path),
                        });
                    }
                } else {
                    depth = 1;
                    current_meta = meta;
                    paragraphs.clear();
                    current_p = None;
                    del_depth = 0;
                    fld_skip_depth = 0;
                    in_t = false;
                }
            }
            continue;
        }

        if depth == 1 && el.has_name(W_NS, "p") {
            if is_empty {
                paragraphs.push(String::new());
            } else {
                depth = 2;
                current_p = Some(String::new());
            }
            continue;
        }

        if current_p.is_some() {
            let enters_del = el.has_name(W_NS, "del");
            let enters_fld =
                el.name.local == "fldSimple" && simple_field_placeholder(&el).is_some();
            if del_depth == 0 && fld_skip_depth == 0 {
                if el.name.local == "fldSimple" {
                    if let Some(placeholder) = simple_field_placeholder(&el)
                        && let Some(p) = current_p.as_mut()
                    {
                        p.push_str(placeholder);
                    }
                } else if el.has_name(W_NS, "t") && !is_empty {
                    in_t = true;
                } else if el.has_name(W_NS, "tab") {
                    if let Some(p) = current_p.as_mut() {
                        p.push('\t');
                    }
                } else if el.has_name(W_NS, "noBreakHyphen") {
                    if let Some(p) = current_p.as_mut() {
                        p.push('\u{2011}');
                    }
                } else if el.has_name(W_NS, "softHyphen") {
                    if let Some(p) = current_p.as_mut() {
                        p.push('\u{00AD}');
                    }
                } else if (el.has_name(W_NS, "br") || el.has_name(W_NS, "cr"))
                    && let Some(p) = current_p.as_mut()
                {
                    p.push('\n');
                }
            }
            if !is_empty {
                if enters_del {
                    del_depth += 1;
                }
                if enters_fld || (fld_skip_depth > 0 && el.name.local == "fldSimple") {
                    fld_skip_depth += 1;
                }
            }
        }
        if !is_empty {
            depth += 1;
        }
    }
}

fn build_unknown_body_element(
    raw_tag: String,
    child_names: BTreeSet<String>,
    index: u32,
    source: &DocumentSource,
    reading_order: u32,
    warnings: &mut Vec<Diagnostic>,
) -> Block {
    let details = if child_names.is_empty() {
        None
    } else {
        Some(child_names.into_iter().collect::<Vec<_>>().join(", "))
    };
    let source_path = format!("/word/document.xml::body/{raw_tag}[{index}]");
    let id = source.object_id("unk", &source_path);
    warnings.push(Diagnostic {
        code: "DOCX_BODY_ELEMENT_UNSUPPORTED".to_owned(),
        severity: DiagnosticSeverity::Warning,
        message: format!(
            "body element {raw_tag} was not interpreted and is preserved as an opaque node"
        ),
        effect: "the element content is retained without semantic interpretation".to_owned(),
        object: Some(id.clone()),
        page: None,
        occurrences: None,
    });
    Block {
        id,
        kind: BlockKind::Unknown,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order,
        source: SourceSpan::new(source_path),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: Default::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Unknown(UnknownBlock { raw_tag, details }),
    }
}

fn simple_field_placeholder(el: &StartElement<'_>) -> Option<&'static str> {
    el.attr_any_local("instr")
        .and_then(crate::sections::field_placeholder)
}

fn is_page_break_element(el: &StartElement<'_>) -> bool {
    el.has_name(W_NS, "br")
        && el
            .attr_ns_or_local(W_NS, "type")
            .is_some_and(|value| value == "page")
}

pub(crate) fn on_off_value(value: Option<&str>) -> bool {
    match value {
        None => true,
        Some(value) => !matches!(value, "0" | "false" | "off"),
    }
}

fn twips_value(value: &str) -> Option<(i64, bool)> {
    let value = value.trim();
    if let Ok(twips) = value.parse::<i64>() {
        return Some((twips, false));
    }
    let (whole, fraction) = value.split_once('.')?;
    let digits = whole.strip_prefix('-').unwrap_or(whole);
    if digits.is_empty()
        || fraction.is_empty()
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let parsed: f64 = value.parse().ok()?;
    let rounded = parsed.round();
    if !rounded.is_finite()
        || (parsed - rounded).abs() > TWIPS_ROUNDING_TOLERANCE
        || rounded.abs() > i64::MAX as f64
    {
        return None;
    }
    Some((rounded as i64, true))
}

pub(crate) fn count_element_rounded_measures(el: &StartElement<'_>) -> usize {
    if el.name.namespace.as_deref() != Some(W_NS) {
        return 0;
    }
    let Some((_, attributes)) = TWIPS_MEASURES
        .iter()
        .find(|(element, _)| *element == el.name.local)
    else {
        return 0;
    };
    attributes
        .iter()
        .filter(|name| {
            el.attr(W_NS, name)
                .and_then(twips_value)
                .is_some_and(|(_, rounded)| rounded)
        })
        .count()
}

pub(crate) fn twips_to_points(value: &str, field: &str) -> Result<f32, DocsightError> {
    let (twips, _) = twips_value(value).ok_or_else(|| DocsightError::MalformedDocument {
        message: format!("{field} must be an integer in twentieths of a point"),
    })?;
    let points = twips as f32 / 20.0;
    if !points.is_finite() {
        return Err(DocsightError::MalformedDocument {
            message: format!("{field} is not a finite measurement"),
        });
    }
    Ok(points)
}

fn attr_points(
    el: &StartElement<'_>,
    names: &[&str],
    field: &str,
) -> Result<Option<f32>, DocsightError> {
    for name in names {
        if let Some(value) = el.attr(W_NS, name) {
            return Ok(Some(twips_to_points(value, field)?));
        }
    }
    Ok(None)
}

fn parse_argb(value: &str) -> Result<u32, DocsightError> {
    if value.len() != 6 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(DocsightError::MalformedDocument {
            message: format!("invalid RGB color {value}"),
        });
    }
    u32::from_str_radix(value, 16)
        .map(|color| color | 0xff000000)
        .map_err(|_| DocsightError::MalformedDocument {
            message: format!("invalid RGB color {value}"),
        })
}

fn parse_half_point_size_val(value: Option<&str>) -> Result<f32, DocsightError> {
    let value = value.ok_or_else(|| DocsightError::MalformedDocument {
        message: "style font size has no value".to_owned(),
    })?;
    let half_points = value
        .parse::<u32>()
        .map_err(|_| DocsightError::MalformedDocument {
            message: format!("style font size is not an unsigned integer: {value}"),
        })?;
    if !(1..=3276).contains(&half_points) {
        return Err(DocsightError::MalformedDocument {
            message: format!("style font size is invalid: {value}"),
        });
    }
    Ok(half_points as f32 / 2.0)
}

fn apply_paragraph_format_child(
    format: &mut ParagraphFormat,
    el: &StartElement<'_>,
) -> Result<(), DocsightError> {
    if el.name.namespace.as_deref() != Some(W_NS) {
        return Ok(());
    }
    match el.name.local {
        "contextualSpacing" => {
            format.contextual_spacing = Some(on_off_value(el.attr(W_NS, "val")));
        }
        "jc" => {
            if let Some(value) = el.attr(W_NS, "val") {
                format.alignment = match value {
                    "left" | "start" => Some(TextAlignment::Left),
                    "center" => Some(TextAlignment::Center),
                    "right" | "end" => Some(TextAlignment::Right),
                    "both" | "distribute" => Some(TextAlignment::Justify),
                    _ => None,
                };
            }
        }
        "spacing" => {
            format.space_before_pt = attr_points(el, &["before"], "paragraph spacing before")?;
            format.space_after_pt = attr_points(el, &["after"], "paragraph spacing after")?;
            if let Some(line) = el.attr(W_NS, "line") {
                let rule = el.attr(W_NS, "lineRule").unwrap_or("auto");
                let raw: i64 =
                    line.trim()
                        .parse()
                        .map_err(|_| DocsightError::MalformedDocument {
                            message: "paragraph line spacing must be an integer".to_owned(),
                        })?;
                if raw <= 0 {
                    return Err(DocsightError::MalformedDocument {
                        message: "paragraph line spacing must be positive".to_owned(),
                    });
                }
                match rule {
                    "auto" => format.line_spacing = Some(raw as f32 / 240.0),
                    "exact" | "atLeast" => {
                        format.line_height_pt = Some(raw as f32 / 20.0);
                        format.exact_line_height = rule == "exact";
                    }
                    _ => {
                        return Err(DocsightError::MalformedDocument {
                            message: format!("unknown paragraph line spacing rule {rule}"),
                        });
                    }
                }
            }
        }
        "ind" => {
            format.indent_left_pt = attr_points(el, &["left", "start"], "left indent")?;
            format.indent_right_pt = attr_points(el, &["right", "end"], "right indent")?;
            let first_line = attr_points(el, &["firstLine"], "first line indent")?;
            let hanging = attr_points(el, &["hanging"], "hanging indent")?;
            format.indent_first_line_pt = match (first_line, hanging) {
                (_, Some(hanging)) => Some(-hanging),
                (Some(first_line), None) => Some(first_line),
                (None, None) => None,
            };
        }
        _ => {}
    }
    Ok(())
}

fn apply_run_format_child(
    format: &mut RunFormat,
    el: &StartElement<'_>,
) -> Result<(), DocsightError> {
    if el.name.namespace.as_deref() != Some(W_NS) {
        return Ok(());
    }
    match el.name.local {
        "rFonts" => {
            format.font_family = el
                .attr(W_NS, "ascii")
                .or_else(|| el.attr(W_NS, "hAnsi"))
                .map(str::to_owned);
        }
        "color" => {
            if let Some(value) = el.attr(W_NS, "val")
                && value != "auto"
            {
                format.color_argb = Some(parse_argb(value)?);
            }
        }
        "sz" => {
            format.font_size_pt = Some(parse_half_point_size_val(el.attr(W_NS, "val"))?);
        }
        "b" => {
            format.bold = Some(on_off_value(el.attr(W_NS, "val")));
        }
        "i" => {
            format.italic = Some(on_off_value(el.attr(W_NS, "val")));
        }
        "u" => {
            format.underline = Some(el.attr(W_NS, "val") != Some("none"));
        }
        _ => {}
    }
    Ok(())
}

fn parse_outline_level_val(value: Option<&str>) -> Result<Option<u8>, DocsightError> {
    let value = value.ok_or_else(|| DocsightError::MalformedDocument {
        message: "outline level has no value".to_owned(),
    })?;
    let zero_based = value
        .parse::<u8>()
        .map_err(|error| DocsightError::MalformedDocument {
            message: format!("invalid outline level: {error}"),
        })?;
    if zero_based == 9 {
        return Ok(None);
    }
    if zero_based > 9 {
        return Err(DocsightError::MalformedDocument {
            message: format!("outline level exceeds the OOXML range: {zero_based}"),
        });
    }
    Ok(Some(
        zero_based.checked_add(1).ok_or_else(block_count_error)?,
    ))
}

fn stream_paragraph_properties(
    reader: &mut XmlReader<'_>,
    is_empty: bool,
    allow_sect_pr: bool,
    rounded_measures: &mut usize,
) -> Result<(ParagraphProps, Option<SectionSpec>), DocsightError> {
    let mut props = ParagraphProps::default();
    if is_empty {
        return Ok((props, None));
    }
    let mut section_spec = None;
    let mut depth = 1_usize;
    let mut in_num_pr = false;
    loop {
        let (el, child_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { name, .. } => {
                if depth == 2 && name.has_name(W_NS, "numPr") {
                    in_num_pr = false;
                }
                depth -= 1;
                if depth == 0 {
                    return Ok((props, section_spec));
                }
                continue;
            }
            XmlEvent::Text(_) => continue,
            XmlEvent::Eof => {
                return Err(DocsightError::MalformedDocument {
                    message: "invalid OOXML: unclosed pPr element".to_owned(),
                });
            }
        };
        *rounded_measures += count_element_rounded_measures(&el);
        if depth == 1 && el.name.namespace.as_deref() == Some(W_NS) {
            match el.name.local {
                "pStyle" => {
                    if props.style_id.is_none() {
                        props.style_id = el.attr(W_NS, "val").map(str::to_owned);
                    }
                }
                "outlineLvl" => {
                    props.outline_level = parse_outline_level_val(el.attr(W_NS, "val"))?;
                }
                "numPr" => {
                    if props.numbering.is_none() {
                        props.numbering = Some(NumberingProperties::default());
                    }
                    if !child_empty {
                        in_num_pr = true;
                    }
                }
                "sectPr" if allow_sect_pr => {
                    section_spec = Some(if child_empty {
                        SectionSpec::default()
                    } else {
                        stream_section_spec(reader, rounded_measures)?
                    });
                    continue;
                }
                _ => {
                    apply_paragraph_format_child(&mut props.paragraph_format, &el)?;
                    props.layout_flags.apply_child(&el);
                }
            }
        } else if depth == 2
            && in_num_pr
            && el.name.namespace.as_deref() == Some(W_NS)
            && let Some(num) = props.numbering.as_mut()
        {
            match el.name.local {
                "numId" => num.num_id = el.attr(W_NS, "val").map(str::to_owned),
                "ilvl" => {
                    num.level = el
                        .attr(W_NS, "val")
                        .map(|value| value.parse::<u8>())
                        .transpose()
                        .map_err(|error| DocsightError::MalformedDocument {
                            message: format!("invalid numbering level: {error}"),
                        })?;
                }
                _ => {}
            }
        }
        if !child_empty {
            depth += 1;
        }
    }
}

fn stream_run_properties(
    reader: &mut XmlReader<'_>,
    is_empty: bool,
    rounded_measures: &mut usize,
) -> Result<(Option<String>, RunFormat), DocsightError> {
    let mut r_style = None;
    let mut format = RunFormat::default();
    if is_empty {
        return Ok((r_style, format));
    }
    let mut depth = 1_usize;
    loop {
        let (el, child_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { .. } => {
                depth -= 1;
                if depth == 0 {
                    return Ok((r_style, format));
                }
                continue;
            }
            XmlEvent::Text(_) => continue,
            XmlEvent::Eof => {
                return Err(DocsightError::MalformedDocument {
                    message: "invalid OOXML: unclosed rPr element".to_owned(),
                });
            }
        };
        *rounded_measures += count_element_rounded_measures(&el);
        if depth == 1 && el.name.namespace.as_deref() == Some(W_NS) {
            if el.name.local == "rStyle" {
                r_style = el.attr(W_NS, "val").map(str::to_owned);
            } else {
                apply_run_format_child(&mut format, &el)?;
            }
        }
        if !child_empty {
            depth += 1;
        }
    }
}

#[derive(Default)]
struct TableProps {
    patch: CellFormatPatch,
    is_header: bool,
    grid_span: Option<u32>,
    v_merge: Option<Option<String>>,
    tbl_style: Option<String>,
}

fn stream_cell_format_patch(
    reader: &mut XmlReader<'_>,
    is_empty: bool,
    rounded_measures: &mut usize,
) -> Result<TableProps, DocsightError> {
    let mut out = TableProps::default();
    if is_empty {
        return Ok(out);
    }
    let mut depth = 1_usize;
    let mut section = "";
    loop {
        let (el, child_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { .. } => {
                depth -= 1;
                if depth == 1 {
                    section = "";
                }
                if depth == 0 {
                    return Ok(out);
                }
                continue;
            }
            XmlEvent::Text(_) => continue,
            XmlEvent::Eof => {
                return Err(DocsightError::MalformedDocument {
                    message: "invalid OOXML: unclosed table/cell properties element".to_owned(),
                });
            }
        };
        *rounded_measures += count_element_rounded_measures(&el);
        if depth == 1 && el.name.namespace.as_deref() == Some(W_NS) {
            match el.name.local {
                "tcMar" | "tblCellMar" => {
                    if !child_empty {
                        section = "mar";
                    }
                }
                "tcBorders" | "tblBorders" => {
                    if !child_empty {
                        section = "borders";
                    }
                }
                "shd" => {
                    if let Some(fill) = el.attr(W_NS, "fill")
                        && fill != "auto"
                    {
                        out.patch.fill = Some(parse_argb(fill)?);
                    }
                }
                "tblHeader" => {
                    out.is_header |= on_off_value(el.attr(W_NS, "val"));
                }
                "gridSpan" => {
                    let value = el
                        .attr(W_NS, "val")
                        .map(|raw| raw.parse::<u32>())
                        .transpose()
                        .map_err(|error| DocsightError::MalformedDocument {
                            message: format!("invalid table grid span: {error}"),
                        })?
                        .unwrap_or(1);
                    if value == 0 {
                        return Err(DocsightError::MalformedDocument {
                            message: "table grid span must be greater than zero".to_owned(),
                        });
                    }
                    out.grid_span = Some(value);
                }
                "vMerge" => {
                    out.v_merge = Some(Some(el.attr(W_NS, "val").unwrap_or("continue").to_owned()));
                }
                "tblStyle" => {
                    out.tbl_style = el.attr(W_NS, "val").map(str::to_owned);
                }
                _ => {}
            }
        } else if depth == 2 && el.name.namespace.as_deref() == Some(W_NS) {
            match section {
                "mar" => {
                    let index = match el.name.local {
                        "top" => Some(0),
                        "end" | "right" => Some(1),
                        "bottom" => Some(2),
                        "start" | "left" => Some(3),
                        _ => None,
                    };
                    if let Some(idx) = index {
                        out.patch.padding[idx] = attr_points(&el, &["w"], "table cell margin")?;
                    }
                }
                "borders" => {
                    let index = match el.name.local {
                        "top" => Some(0),
                        "right" => Some(1),
                        "bottom" => Some(2),
                        "left" => Some(3),
                        "insideH" => Some(4),
                        "insideV" => Some(5),
                        _ => None,
                    };
                    if let Some(idx) = index {
                        let style = el.attr(W_NS, "val").unwrap_or("single");
                        out.patch.borders[idx] = Some(match style {
                            "nil" | "none" => None,
                            "single" => {
                                let raw = el
                                    .attr(W_NS, "sz")
                                    .unwrap_or("4")
                                    .parse::<u32>()
                                    .map_err(|_| DocsightError::MalformedDocument {
                                        message: "table border size must be an unsigned integer"
                                            .to_owned(),
                                    })?;
                                let color = el
                                    .attr(W_NS, "color")
                                    .filter(|color| *color != "auto")
                                    .map(parse_argb)
                                    .transpose()?
                                    .unwrap_or(0xff000000);
                                Some(CellBorder {
                                    width_pt: raw as f32 / 8.0,
                                    color_argb: color,
                                })
                            }
                            _ => {
                                return Err(DocsightError::UnsupportedFeature {
                                    feature: format!("DOCX table border style {style}"),
                                });
                            }
                        });
                    }
                }
                _ => {}
            }
        }
        if !child_empty {
            depth += 1;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_cell_patch(
    format: &mut CellFormat,
    patch: &CellFormatPatch,
    row: u32,
    column: u32,
    row_span: u32,
    column_span: u32,
    rows: u32,
    columns: u32,
) {
    for index in 0..4 {
        if let Some(padding) = patch.padding[index] {
            format.padding_pt[index] = padding;
        }
        let inner = match index {
            0 if row > 0 => Some(4),
            1 if column.saturating_add(column_span.max(1)) < columns => Some(5),
            2 if row.saturating_add(row_span.max(1)) < rows => Some(4),
            3 if column > 0 => Some(5),
            _ => None,
        };
        if let Some(border) = inner
            .and_then(|inner| patch.borders[inner])
            .or(patch.borders[index])
        {
            format.borders[index] = border;
        }
    }
    format.fill_argb = patch.fill.or(format.fill_argb);
}

fn merge_paragraph_format(target: &mut ParagraphFormat, source: &ParagraphFormat) {
    target.contextual_spacing = source.contextual_spacing.or(target.contextual_spacing);
    if source.line_height_pt.is_some() || source.line_spacing.is_some() {
        target.line_height_pt = source.line_height_pt;
        target.exact_line_height = source.exact_line_height;
        target.line_spacing = source.line_spacing;
    }
    target.alignment = source.alignment.or(target.alignment);
    target.space_before_pt = source.space_before_pt.or(target.space_before_pt);
    target.space_after_pt = source.space_after_pt.or(target.space_after_pt);
    target.indent_left_pt = source.indent_left_pt.or(target.indent_left_pt);
    target.indent_right_pt = source.indent_right_pt.or(target.indent_right_pt);
    target.indent_first_line_pt = source.indent_first_line_pt.or(target.indent_first_line_pt);
}

fn merge_run_format(target: &mut RunFormat, source: &RunFormat) {
    if source.font_family.is_some() {
        target.font_family = source.font_family.clone();
    }
    target.font_size_pt = source.font_size_pt.or(target.font_size_pt);
    target.bold = source.bold.or(target.bold);
    target.italic = source.italic.or(target.italic);
    target.color_argb = source.color_argb.or(target.color_argb);
    target.underline = source.underline.or(target.underline);
}

fn parse_styles_and_defaults(
    xml_opt: Option<&str>,
    rounded_measures: &mut usize,
) -> Result<(ResolvedStyles, ParagraphDefaults), DocsightError> {
    let Some(xml) = xml_opt else {
        return Ok((ResolvedStyles::default(), ParagraphDefaults::default()));
    };
    let mut raw_styles: BTreeMap<String, StyleDefinition> = BTreeMap::new();
    let mut defaults = ParagraphDefaults::default();
    let mut reader = XmlReader::new(xml);
    let mut depth = 0_usize;
    let mut in_doc_defaults = false;
    let mut default_section = "";
    let mut active_style: Option<(String, StyleDefinition)> = None;
    loop {
        let (el, is_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { name, .. } => {
                if depth == 2 && name.has_name(W_NS, "docDefaults") {
                    in_doc_defaults = false;
                }
                if depth == 3 && in_doc_defaults {
                    default_section = "";
                }
                if depth == 2
                    && name.has_name(W_NS, "style")
                    && let Some((style_id, def)) = active_style.take()
                {
                    raw_styles.insert(style_id, def);
                }
                depth = depth.saturating_sub(1);
                continue;
            }
            XmlEvent::Text(_) => continue,
            XmlEvent::Eof => break,
        };
        *rounded_measures += count_element_rounded_measures(&el);

        if depth == 1 && el.name.namespace.as_deref() == Some(W_NS) {
            if el.name.local == "docDefaults" && !is_empty {
                in_doc_defaults = true;
            } else if el.name.local == "style" {
                let kind = el.attr(W_NS, "type");
                if matches!(kind, Some("paragraph" | "character" | "table")) {
                    let style_id = el.attr(W_NS, "styleId").ok_or_else(|| {
                        DocsightError::MalformedDocument {
                            message: "paragraph style has no styleId".to_owned(),
                        }
                    })?;
                    if kind == Some("paragraph")
                        && defaults.style_id.is_none()
                        && el
                            .attr(W_NS, "default")
                            .is_some_and(|value| on_off_value(Some(value)))
                    {
                        defaults.style_id = Some(style_id.to_owned());
                    }
                    if is_empty {
                        raw_styles.insert(style_id.to_owned(), StyleDefinition::default());
                    } else {
                        active_style = Some((style_id.to_owned(), StyleDefinition::default()));
                    }
                }
            }
        } else if in_doc_defaults && depth == 2 && el.name.namespace.as_deref() == Some(W_NS) {
            if el.name.local == "pPrDefault" && !is_empty {
                default_section = "p";
            } else if el.name.local == "rPrDefault" && !is_empty {
                default_section = "r";
            }
        } else if in_doc_defaults && depth == 3 && el.name.namespace.as_deref() == Some(W_NS) {
            if default_section == "p" && el.name.local == "pPr" {
                let (props, _) =
                    stream_paragraph_properties(&mut reader, is_empty, false, rounded_measures)?;
                defaults.paragraph_format = props.paragraph_format;
                defaults.layout_flags = props.layout_flags;
                continue;
            } else if default_section == "r" && el.name.local == "rPr" {
                let (_, fmt) = stream_run_properties(&mut reader, is_empty, rounded_measures)?;
                defaults.run_format = fmt;
                continue;
            }
        } else if depth == 2 && active_style.is_some() && el.name.namespace.as_deref() == Some(W_NS)
        {
            match el.name.local {
                "name" => {
                    if let Some((_, def)) = active_style.as_mut() {
                        def.name = el.attr(W_NS, "val").map(str::to_owned);
                    }
                }
                "basedOn" => {
                    if let Some((_, def)) = active_style.as_mut() {
                        def.based_on = el.attr(W_NS, "val").map(str::to_owned);
                    }
                }
                "pPr" => {
                    let (props, _) = stream_paragraph_properties(
                        &mut reader,
                        is_empty,
                        false,
                        rounded_measures,
                    )?;
                    if let Some((_, def)) = active_style.as_mut() {
                        def.paragraph_format = props.paragraph_format;
                        def.layout_flags = props.layout_flags;
                        def.outline_level = props.outline_level;
                        def.numbering = props.numbering;
                    }
                    continue;
                }
                "rPr" => {
                    let (_, fmt) = stream_run_properties(&mut reader, is_empty, rounded_measures)?;
                    if let Some((_, def)) = active_style.as_mut() {
                        def.run_format = fmt;
                    }
                    continue;
                }
                "tcPr" => {
                    let table_props =
                        stream_cell_format_patch(&mut reader, is_empty, rounded_measures)?;
                    if let Some((_, def)) = active_style.as_mut() {
                        def.tc_patch = Some(table_props.patch);
                    }
                    continue;
                }
                "tblPr" => {
                    let table_props =
                        stream_cell_format_patch(&mut reader, is_empty, rounded_measures)?;
                    if let Some((_, def)) = active_style.as_mut() {
                        def.tbl_patch = Some(table_props.patch);
                    }
                    continue;
                }
                _ => {}
            }
        }
        if !is_empty {
            depth += 1;
        }
    }
    let resolved = resolve_styles(&raw_styles)?;
    Ok((resolved, defaults))
}

fn resolve_styles(
    raw_styles: &BTreeMap<String, StyleDefinition>,
) -> Result<ResolvedStyles, DocsightError> {
    let mut map = HashMap::with_capacity(raw_styles.len());
    let mut order = Vec::with_capacity(raw_styles.len());
    for style_id in raw_styles.keys() {
        let resolved = resolve_single_style(style_id, raw_styles)?;
        map.insert(style_id.clone(), resolved);
        order.push(style_id.clone());
    }
    Ok(ResolvedStyles { map, order })
}

fn resolve_single_style(
    style_id: &str,
    raw_styles: &BTreeMap<String, StyleDefinition>,
) -> Result<ResolvedStyle, DocsightError> {
    let mut chain: Vec<(&str, &StyleDefinition)> = Vec::new();
    let mut visited: Vec<&str> = Vec::new();
    let mut current: Option<&str> = Some(style_id);
    let mut missing_parent: Option<&str> = None;
    while let Some(key) = current {
        if visited.contains(&key) {
            return Err(DocsightError::MalformedDocument {
                message: format!("cycle detected in style inheritance: {key}"),
            });
        }
        if chain.len() >= MAX_STYLE_DEPTH {
            return Err(DocsightError::ResourceLimit {
                resource: "style inheritance depth".to_owned(),
                limit: MAX_STYLE_DEPTH as u64,
            });
        }
        let Some(definition) = raw_styles.get(key) else {
            missing_parent = Some(key);
            break;
        };
        visited.push(key);
        chain.push((key, definition));
        current = definition.based_on.as_deref();
    }

    let mut heading_level = None;
    let mut numbering = None;
    for (key, def) in &chain {
        if heading_level.is_none() {
            heading_level = def
                .outline_level
                .or_else(|| def.name.as_deref().and_then(heading_level_from_label))
                .or_else(|| heading_level_from_label(key));
        }
        if numbering.is_none() && def.numbering.is_some() {
            numbering = def.numbering.clone();
        }
    }
    if heading_level.is_none() {
        heading_level = missing_parent.and_then(heading_level_from_label);
    }

    let mut paragraph_format = ParagraphFormat::default();
    let mut layout_flags = StyleLayoutFlags::default();
    let mut run_format = RunFormat::default();
    let mut cell_format_chain = Vec::new();
    for (_, def) in chain.iter().rev() {
        merge_paragraph_format(&mut paragraph_format, &def.paragraph_format);
        layout_flags.merge(def.layout_flags);
        merge_run_format(&mut run_format, &def.run_format);
        if let Some(patch) = def.tc_patch.as_ref().or(def.tbl_patch.as_ref())
            && !patch.is_empty()
        {
            cell_format_chain.push(patch.clone());
        }
    }

    let self_def = raw_styles.get(style_id);
    Ok(ResolvedStyle {
        name: self_def.and_then(|d| d.name.clone()),
        based_on: self_def.and_then(|d| d.based_on.clone()),
        paragraph_format,
        layout_flags,
        run_format,
        heading_level,
        numbering,
        cell_format_chain,
    })
}

fn heading_level_from_label(label: &str) -> Option<u8> {
    let normalized: String = label
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    let suffix = normalized.strip_prefix("heading")?;
    let level = suffix.parse::<u8>().ok()?;
    (1..=9).contains(&level).then_some(level)
}

struct RawNumberDef {
    num_id: String,
    abstract_id: Option<String>,
    overrides: Vec<(u8, Option<u32>)>,
}

fn parse_numbering(xml: Option<&str>) -> Result<NumberingDefinitions, DocsightError> {
    let Some(xml) = xml else {
        return Ok(NumberingDefinitions::default());
    };
    let mut abstract_numbers: BTreeMap<String, BTreeMap<u8, NumberingLevel>> = BTreeMap::new();
    let mut raw_nums: Vec<RawNumberDef> = Vec::new();
    let mut reader = XmlReader::new(xml);
    let mut depth = 0_usize;
    let mut current_abstract: Option<(String, BTreeMap<u8, NumberingLevel>)> = None;
    let mut current_lvl: Option<(u8, NumberingLevel)> = None;
    let mut current_num: Option<RawNumberDef> = None;
    let mut current_override: Option<(u8, Option<u32>)> = None;
    let mut dummy_rounded = 0_usize;
    loop {
        let (el, is_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { name, .. } => {
                if depth == 3
                    && current_abstract.is_some()
                    && name.has_name(W_NS, "lvl")
                    && let Some((ilvl, def)) = current_lvl.take()
                    && let Some((_, levels)) = current_abstract.as_mut()
                {
                    levels.insert(ilvl, def);
                }
                if depth == 2
                    && name.has_name(W_NS, "abstractNum")
                    && let Some((id, levels)) = current_abstract.take()
                {
                    abstract_numbers.insert(id, levels);
                }
                if depth == 3
                    && current_num.is_some()
                    && name.has_name(W_NS, "lvlOverride")
                    && let Some(ov) = current_override.take()
                    && let Some(num) = current_num.as_mut()
                {
                    num.overrides.push(ov);
                }
                if depth == 2
                    && name.has_name(W_NS, "num")
                    && let Some(num) = current_num.take()
                {
                    raw_nums.push(num);
                }
                depth = depth.saturating_sub(1);
                continue;
            }
            XmlEvent::Text(_) => continue,
            XmlEvent::Eof => break,
        };
        if el.name.namespace.as_deref() == Some(W_NS) {
            if depth == 1 && el.name.local == "abstractNum" {
                let abstract_id = el.attr(W_NS, "abstractNumId").ok_or_else(|| {
                    DocsightError::MalformedDocument {
                        message: "abstractNum has no abstractNumId".to_owned(),
                    }
                })?;
                if is_empty {
                    abstract_numbers.insert(abstract_id.to_owned(), BTreeMap::new());
                } else {
                    current_abstract = Some((abstract_id.to_owned(), BTreeMap::new()));
                }
            } else if depth == 2 && current_abstract.is_some() && el.name.local == "lvl" {
                let level = el
                    .attr(W_NS, "ilvl")
                    .and_then(|value| value.parse::<u8>().ok())
                    .ok_or_else(|| DocsightError::MalformedDocument {
                        message: "numbering level has no ilvl".to_owned(),
                    })?;
                if is_empty {
                    if let Some((_, levels)) = current_abstract.as_mut() {
                        levels.insert(
                            level,
                            NumberingLevel {
                                start: 1,
                                ..Default::default()
                            },
                        );
                    }
                } else {
                    current_lvl = Some((
                        level,
                        NumberingLevel {
                            start: 1,
                            ..Default::default()
                        },
                    ));
                }
            } else if depth == 3 && current_lvl.is_some() {
                match el.name.local {
                    "numFmt" => {
                        if let Some((_, def)) = current_lvl.as_mut() {
                            def.format = el.attr(W_NS, "val").map(str::to_owned);
                        }
                    }
                    "lvlText" => {
                        if let Some((_, def)) = current_lvl.as_mut() {
                            def.pattern = el.attr(W_NS, "val").map(str::to_owned);
                        }
                    }
                    "start" => {
                        if let Some(value) = el.attr(W_NS, "val") {
                            let start = value.parse::<u32>().map_err(|_| {
                                DocsightError::MalformedDocument {
                                    message: "numbering start must be an unsigned integer"
                                        .to_owned(),
                                }
                            })?;
                            if let Some((_, def)) = current_lvl.as_mut() {
                                def.start = start;
                            }
                        }
                    }
                    "rPr" => {
                        let (_, fmt) =
                            stream_run_properties(&mut reader, is_empty, &mut dummy_rounded)?;
                        if let Some((_, def)) = current_lvl.as_mut() {
                            def.format_properties = fmt;
                        }
                        continue;
                    }
                    "pPr" => {
                        let (props, _) = stream_paragraph_properties(
                            &mut reader,
                            is_empty,
                            false,
                            &mut dummy_rounded,
                        )?;
                        if let Some((_, def)) = current_lvl.as_mut() {
                            def.paragraph_format = props.paragraph_format;
                        }
                        continue;
                    }
                    _ => {}
                }
            } else if depth == 1 && el.name.local == "num" {
                let num_id =
                    el.attr(W_NS, "numId")
                        .ok_or_else(|| DocsightError::MalformedDocument {
                            message: "num has no numId".to_owned(),
                        })?;
                if is_empty {
                    raw_nums.push(RawNumberDef {
                        num_id: num_id.to_owned(),
                        abstract_id: None,
                        overrides: Vec::new(),
                    });
                } else {
                    current_num = Some(RawNumberDef {
                        num_id: num_id.to_owned(),
                        abstract_id: None,
                        overrides: Vec::new(),
                    });
                }
            } else if depth == 2 && current_num.is_some() {
                if el.name.local == "abstractNumId" {
                    if let Some(num) = current_num.as_mut() {
                        num.abstract_id = el.attr(W_NS, "val").map(str::to_owned);
                    }
                } else if el.name.local == "lvlOverride" {
                    let level = el
                        .attr(W_NS, "ilvl")
                        .ok_or_else(|| DocsightError::MalformedDocument {
                            message: "numbering override has no level".to_owned(),
                        })?
                        .parse::<u8>()
                        .map_err(|_| DocsightError::MalformedDocument {
                            message: "numbering override level must be an integer".to_owned(),
                        })?;
                    if is_empty {
                        if let Some(num) = current_num.as_mut() {
                            num.overrides.push((level, None));
                        }
                    } else {
                        current_override = Some((level, None));
                    }
                }
            } else if depth == 3
                && current_override.is_some()
                && el.name.local == "startOverride"
                && let Some(value) = el.attr(W_NS, "val")
            {
                let start = value
                    .parse::<u32>()
                    .map_err(|_| DocsightError::MalformedDocument {
                        message: "numbering start override must be an unsigned integer".to_owned(),
                    })?;
                if let Some((_, start_ov)) = current_override.as_mut() {
                    *start_ov = Some(start);
                }
            }
        }
        if !is_empty {
            depth += 1;
        }
    }

    let mut numbers = BTreeMap::new();
    let mut levels = BTreeMap::new();
    for raw in raw_nums {
        let Some(abstract_id) = raw.abstract_id else {
            continue;
        };
        numbers.insert(raw.num_id.clone(), abstract_id.clone());
        if let Some(abstract_levels) = abstract_numbers.get(&abstract_id) {
            for (level, definition) in abstract_levels {
                levels.insert((raw.num_id.clone(), *level), definition.clone());
            }
        }
        for (level, start_override) in raw.overrides {
            if let Some(start) = start_override {
                let definition = levels
                    .get_mut(&(raw.num_id.clone(), level))
                    .ok_or_else(|| DocsightError::MalformedDocument {
                        message: "numbering start override has no level definition".to_owned(),
                    })?;
                definition.start = start;
            }
        }
    }
    Ok(NumberingDefinitions { numbers, levels })
}

fn resolve_list_marker(
    reference: Option<(String, u8)>,
    numbering: &NumberingDefinitions,
    warnings: &mut Vec<Diagnostic>,
) -> Option<ListMarker> {
    let (num_id, level) = reference?;
    let definition = numbering
        .numbers
        .get(&num_id)
        .and_then(|_| numbering.levels.get(&(num_id.clone(), level)));
    let (format, pattern, ordered) = match definition {
        Some(definition) => {
            if definition.format.is_none() {
                warnings.push(Diagnostic::warning(
                    "DOCX_NUMBERING_FORMAT_MISSING",
                    format!("numbering format is missing for numId {num_id}"),
                    "the list item ordering semantics are unavailable",
                ));
            }
            let ordered = definition
                .format
                .as_deref()
                .map(|value| value != "bullet" && value != "none");
            (
                definition.format.clone(),
                definition.pattern.clone(),
                ordered,
            )
        }
        None => {
            warnings.push(Diagnostic::warning(
                "DOCX_NUMBERING_UNRESOLVED",
                format!("numbering definition was not resolved for numId {num_id}"),
                "the list item marker format is unknown",
            ));
            (None, None, None)
        }
    };
    Some(ListMarker {
        numbering_id: num_id,
        format_properties: definition.map(|definition| definition.format_properties.clone()),
        level,
        format,
        pattern,
        ordered,
    })
}

fn realize_numbering(
    blocks: &mut [Block],
    definitions: &NumberingDefinitions,
    counters: &mut BTreeMap<(String, u8), u32>,
) -> Result<(), DocsightError> {
    for block in blocks {
        match &mut block.content {
            BlockContent::ListItem(item) => {
                let Some(id) = item.numbering_id.as_deref() else {
                    continue;
                };
                let key = (id.to_owned(), item.level);
                let Some(definition) = definitions.levels.get(&key) else {
                    continue;
                };
                if block.source.path.contains("::part[") {
                    item.marker = None;
                    continue;
                }
                let next = match counters.get(&key) {
                    Some(previous) => {
                        previous
                            .checked_add(1)
                            .ok_or_else(|| DocsightError::ResourceLimit {
                                resource: "list numbering counter".to_owned(),
                                limit: u64::from(u32::MAX),
                            })?
                    }
                    None => definition.start,
                };
                counters.retain(|(list, level), _| list != id || *level <= item.level);
                counters.insert(key, next);
                if item.format.as_deref() == Some("none") {
                    item.marker = None;
                    continue;
                }
                if let Some(pattern) = &item.pattern {
                    let mut marker = pattern.clone();
                    for level in 0..9_u8 {
                        let placeholder = format!("%{}", level + 1);
                        if !marker.contains(&placeholder) {
                            continue;
                        }
                        let level_definition = definitions
                            .levels
                            .get(&(id.to_owned(), level))
                            .ok_or_else(|| DocsightError::MalformedDocument {
                                message: format!("list marker references undefined level {level}"),
                            })?;
                        let number = counters
                            .get(&(id.to_owned(), level))
                            .copied()
                            .unwrap_or(level_definition.start);
                        let text = match level_definition.format.as_deref() {
                            Some("decimal") => number.to_string(),
                            Some("decimalZero") => format!("{number:02}"),
                            Some("lowerRoman" | "upperRoman" | "lowerLetter" | "upperLetter") => {
                                docsight_core::format_ooxml_number(
                                    number,
                                    level_definition.format.as_deref(),
                                )?
                            }
                            Some("bullet") => continue,
                            other => {
                                return Err(DocsightError::UnsupportedFeature {
                                    feature: format!("DOCX numbering format {other:?}"),
                                });
                            }
                        };
                        marker = marker.replace(&placeholder, &text);
                    }
                    item.marker = Some(marker);
                }
            }
            BlockContent::Table(table) => {
                for cell in &mut table.cells {
                    realize_numbering(&mut cell.blocks, definitions, counters)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn merge_numbering(
    direct: Option<NumberingProperties>,
    inherited: Option<NumberingProperties>,
) -> Option<(String, u8)> {
    let direct = direct.unwrap_or_default();
    let inherited = inherited.unwrap_or_default();
    let num_id = direct.num_id.or(inherited.num_id)?;
    let level = direct.level.or(inherited.level).unwrap_or(0);
    Some((num_id, level))
}

struct RawRun {
    text: String,
    r_style: Option<String>,
    direct_format: RunFormat,
    source_suffix: String,
}

struct ActiveRun {
    run_index: usize,
    r_style: Option<String>,
    direct_format: RunFormat,
    text_buf: String,
}

struct ActivePlaceholderField {
    segment_index: usize,
    slot_index: usize,
    captured_first_run: bool,
    in_first_run: bool,
    depth: usize,
}

struct PendingHyperlink {
    target: Option<String>,
    text: String,
    depth: usize,
}

struct ActiveDrawing {
    slot: usize,
    depth: usize,
}

struct StreamedParagraph {
    blocks: Vec<Block>,
    warnings: Vec<Diagnostic>,
    section_spec: Option<SectionSpec>,
}

#[allow(clippy::too_many_arguments)]
fn stream_paragraph(
    reader: &mut XmlReader<'_>,
    is_empty: bool,
    base_path: &str,
    source: &DocumentSource,
    styles: &ResolvedStyles,
    defaults: &ParagraphDefaults,
    numbering: &NumberingDefinitions,
    reading_order: &mut u32,
    mut body_ctx: Option<&mut BodyContext<'_>>,
    rounded_measures: &mut usize,
    insertions: &mut usize,
    deletions: &mut usize,
) -> Result<StreamedParagraph, DocsightError> {
    let mut props = ParagraphProps::default();
    let mut section_spec = None;
    let mut texts = vec![String::new()];
    let mut leading_page_break = false;
    let mut unknown = BTreeSet::new();
    let mut run_segments: Vec<Vec<RawRun>> = vec![Vec::new()];
    let mut drawings: Vec<DrawingFacts> = Vec::new();
    let mut active_drawings: Vec<ActiveDrawing> = Vec::new();
    let mut hyperlink_slots: Vec<Option<(String, String)>> = Vec::new();
    let mut hyperlink_stack: Vec<(usize, PendingHyperlink)> = Vec::new();
    let mut active_run: Option<ActiveRun> = None;
    let mut active_run_depth = 0_usize;
    let mut placeholder_fields: Vec<ActivePlaceholderField> = Vec::new();
    let mut del_depth = 0_usize;
    let mut in_t_depth = 0_usize;
    let mut run_index = 0_usize;
    let mut field_index = 0_usize;
    let mut tag_stack: Vec<String> = Vec::new();

    if !is_empty {
        loop {
            let (el, child_empty) = match reader.next_event()? {
                XmlEvent::Start(el) => (el, false),
                XmlEvent::Empty(el) => (el, true),
                XmlEvent::Text(chunk) => {
                    if in_t_depth > 0 && del_depth == 0 {
                        if placeholder_fields.is_empty()
                            && let Some(last) = texts.last_mut()
                        {
                            last.push_str(&chunk);
                        }
                        if placeholder_fields.is_empty()
                            && active_run_depth == 2
                            && let Some(run) = active_run.as_mut()
                        {
                            run.text_buf.push_str(&chunk);
                        }
                        if placeholder_fields.is_empty() {
                            for (_, link) in &mut hyperlink_stack {
                                link.text.push_str(&chunk);
                            }
                        }
                    }
                    continue;
                }
                XmlEvent::End { name, .. } => {
                    if tag_stack.is_empty() {
                        break;
                    }
                    tag_stack.pop();
                    if name.has_name(W_NS, "t") && in_t_depth > 0 {
                        in_t_depth -= 1;
                    }
                    if name.has_name(W_NS, "del") && del_depth > 0 {
                        del_depth -= 1;
                    }
                    for (_, link) in &mut hyperlink_stack {
                        link.depth = link.depth.saturating_sub(1);
                    }
                    if hyperlink_stack
                        .last()
                        .is_some_and(|(_, link)| link.depth == 0)
                        && let Some((slot, link)) = hyperlink_stack.pop()
                        && let Some(target) = link.target
                        && !link.text.trim().is_empty()
                    {
                        hyperlink_slots[slot] = Some((target, link.text));
                    }
                    active_drawings.retain_mut(|d| {
                        d.depth -= 1;
                        d.depth > 0
                    });
                    for field in &mut placeholder_fields {
                        if field.in_first_run && name.has_name(W_NS, "r") {
                            field.in_first_run = false;
                        }
                        field.depth = field.depth.saturating_sub(1);
                    }
                    if placeholder_fields.last().is_some_and(|f| f.depth == 0) {
                        placeholder_fields.pop();
                    }
                    if active_run_depth > 0 {
                        active_run_depth -= 1;
                        if active_run_depth == 0
                            && let Some(run) = active_run.take()
                            && !run.text_buf.is_empty()
                            && let Some(seg) = run_segments.last_mut()
                        {
                            seg.push(RawRun {
                                text: run.text_buf,
                                r_style: run.r_style,
                                direct_format: run.direct_format,
                                source_suffix: format!("r[{}]", run.run_index),
                            });
                        }
                    }
                    continue;
                }
                XmlEvent::Eof => {
                    return Err(DocsightError::MalformedDocument {
                        message: "invalid OOXML: unclosed p element".to_owned(),
                    });
                }
            };

            *rounded_measures += count_element_rounded_measures(&el);
            count_tracked_change(&el, insertions, deletions);

            let depth_in_p = tag_stack.len();
            if depth_in_p == 0 && el.has_name(W_NS, "pPr") {
                let (p_props, sect) = stream_paragraph_properties(
                    reader,
                    child_empty,
                    body_ctx.is_some(),
                    rounded_measures,
                )?;
                props = p_props;
                section_spec = sect;
                continue;
            }

            if depth_in_p == 0 {
                if !KNOWN_PARAGRAPH_CHILDREN.contains(&el.name.local) {
                    unknown.insert(format!("p/{}", el.name.local));
                }
            } else if depth_in_p == 1
                && let Some(parent_name) = tag_stack.last()
                && RUN_CONTAINERS.contains(&parent_name.as_str())
                && !KNOWN_RUN_CHILDREN.contains(&el.name.local)
            {
                unknown.insert(format!("{parent_name}/{}", el.name.local));
            }
            if el.name.local == "oMath" {
                unknown.insert("oMath".to_owned());
            }

            let mut started_drawing = false;
            let mut started_hyperlink = false;
            if let Some(ctx) = body_ctx.as_deref_mut() {
                if matches!(
                    el.name.local,
                    "footnoteReference" | "endnoteReference" | "commentRangeStart"
                ) && let Some(id) = el.attr_ns_or_local(W_NS, "id")
                    && id != "-1"
                    && id != "0"
                {
                    let target = match el.name.local {
                        "commentRangeStart" => &mut ctx.comment_anchors,
                        "footnoteReference" => &mut ctx.footnote_anchors,
                        _ => &mut ctx.endnote_anchors,
                    };
                    target
                        .entry(id.to_owned())
                        .or_insert_with(|| base_path.to_owned());
                }
                for active in &active_drawings {
                    drawings[active.slot].observe(&el);
                }
                if el.has_name(W_NS, "drawing") || el.has_name(W_NS, "pict") {
                    let mut facts = DrawingFacts::default();
                    facts.observe(&el);
                    drawings.push(facts);
                    if !child_empty {
                        started_drawing = true;
                    }
                }
                if el.has_name(W_NS, "hyperlink") && !child_empty {
                    let target = if let Some(r_id) = el.attr(R_NS, "id") {
                        ctx.rels.get(r_id).map(|(_, t)| t.clone())
                    } else {
                        el.attr_ns_or_local(W_NS, "anchor").map(|a| format!("#{a}"))
                    };
                    let slot = hyperlink_slots.len();
                    hyperlink_slots.push(None);
                    hyperlink_stack.push((
                        slot,
                        PendingHyperlink {
                            target,
                            text: String::new(),
                            depth: 1,
                        },
                    ));
                    started_hyperlink = true;
                }
            }

            if !child_empty {
                for active in &mut active_drawings {
                    active.depth += 1;
                }
            }
            if started_drawing {
                active_drawings.push(ActiveDrawing {
                    slot: drawings.len() - 1,
                    depth: 1,
                });
            }

            let is_del = el.has_name(W_NS, "del");
            let is_placeholder_fld =
                el.name.local == "fldSimple" && simple_field_placeholder(&el).is_some();
            let mut started_run = false;
            let mut started_placeholder_fld = false;

            if del_depth == 0 {
                if !placeholder_fields.is_empty() {
                    if let Some(field) = placeholder_fields.last_mut() {
                        if !field.captured_first_run && el.has_name(W_NS, "r") && !child_empty {
                            field.captured_first_run = true;
                            field.in_first_run = true;
                        } else if field.in_first_run && el.has_name(W_NS, "rPr") {
                            let (r_style, fmt) =
                                stream_run_properties(reader, child_empty, rounded_measures)?;
                            let raw_run = &mut run_segments[field.segment_index][field.slot_index];
                            raw_run.r_style = r_style;
                            raw_run.direct_format = fmt;
                            continue;
                        }
                    }
                } else if is_placeholder_fld {
                    if let Some(placeholder) = simple_field_placeholder(&el) {
                        if let Some(last) = texts.last_mut() {
                            last.push_str(placeholder);
                        }
                        for (_, link) in &mut hyperlink_stack {
                            link.text.push_str(placeholder);
                        }
                        field_index += 1;
                        let seg_idx = run_segments.len() - 1;
                        let slot_idx = run_segments[seg_idx].len();
                        run_segments[seg_idx].push(RawRun {
                            text: placeholder.to_owned(),
                            r_style: None,
                            direct_format: RunFormat::default(),
                            source_suffix: format!("fldSimple[{field_index}]"),
                        });
                        if !child_empty {
                            started_placeholder_fld = true;
                            placeholder_fields.push(ActivePlaceholderField {
                                segment_index: seg_idx,
                                slot_index: slot_idx,
                                captured_first_run: false,
                                in_first_run: false,
                                depth: 1,
                            });
                        }
                    }
                } else if el.has_name(W_NS, "r") && active_run_depth == 0 {
                    run_index += 1;
                    if !child_empty {
                        active_run = Some(ActiveRun {
                            run_index,
                            r_style: None,
                            direct_format: RunFormat::default(),
                            text_buf: String::new(),
                        });
                        active_run_depth = 1;
                        started_run = true;
                    }
                } else if active_run_depth == 1 && el.has_name(W_NS, "rPr") {
                    let (r_style, fmt) =
                        stream_run_properties(reader, child_empty, rounded_measures)?;
                    if let Some(run) = active_run.as_mut() {
                        run.r_style = r_style;
                        run.direct_format = fmt;
                    }
                    continue;
                } else if el.has_name(W_NS, "t") {
                    if !child_empty {
                        in_t_depth += 1;
                    }
                } else if el.has_name(W_NS, "tab") {
                    if let Some(last) = texts.last_mut() {
                        last.push('\t');
                    }
                    if active_run_depth == 1
                        && let Some(run) = active_run.as_mut()
                    {
                        run.text_buf.push('\t');
                    }
                    for (_, link) in &mut hyperlink_stack {
                        link.text.push('\t');
                    }
                } else if el.has_name(W_NS, "noBreakHyphen") {
                    if let Some(last) = texts.last_mut() {
                        last.push('\u{2011}');
                    }
                    if active_run_depth == 1
                        && let Some(run) = active_run.as_mut()
                    {
                        run.text_buf.push('\u{2011}');
                    }
                    for (_, link) in &mut hyperlink_stack {
                        link.text.push('\u{2011}');
                    }
                } else if el.has_name(W_NS, "softHyphen") {
                    if let Some(last) = texts.last_mut() {
                        last.push('\u{00AD}');
                    }
                    if active_run_depth == 1
                        && let Some(run) = active_run.as_mut()
                    {
                        run.text_buf.push('\u{00AD}');
                    }
                    for (_, link) in &mut hyperlink_stack {
                        link.text.push('\u{00AD}');
                    }
                } else if el.has_name(W_NS, "br") || el.has_name(W_NS, "cr") {
                    if is_page_break_element(&el) {
                        let first_segment_empty = texts.len() == 1 && texts[0].trim().is_empty();
                        if first_segment_empty {
                            leading_page_break = true;
                        } else {
                            texts.push(String::new());
                        }
                        if active_run_depth == 1
                            && let Some(run) = active_run.as_mut()
                        {
                            if !run.text_buf.is_empty()
                                && let Some(seg) = run_segments.last_mut()
                            {
                                seg.push(RawRun {
                                    text: std::mem::take(&mut run.text_buf),
                                    r_style: run.r_style.clone(),
                                    direct_format: run.direct_format.clone(),
                                    source_suffix: format!("r[{}]", run.run_index),
                                });
                            }
                            let first_run_seg_empty = run_segments.len() == 1
                                && run_segments[0].iter().all(|r| r.text.trim().is_empty());
                            if !first_run_seg_empty {
                                run_segments.push(Vec::new());
                            }
                        }
                    } else {
                        if let Some(last) = texts.last_mut() {
                            last.push('\n');
                        }
                        if active_run_depth == 1
                            && let Some(run) = active_run.as_mut()
                        {
                            run.text_buf.push('\n');
                        }
                        for (_, link) in &mut hyperlink_stack {
                            link.text.push('\n');
                        }
                    }
                }
            }

            if el.has_name(W_NS, "rPr") && del_depth > 0 {
                let _ = stream_run_properties(reader, child_empty, rounded_measures)?;
                continue;
            }
            if !child_empty {
                if active_run_depth > 0 && !started_run {
                    active_run_depth += 1;
                }
                if !placeholder_fields.is_empty() {
                    let skip = usize::from(started_placeholder_fld);
                    let len = placeholder_fields.len();
                    for field in &mut placeholder_fields[..len - skip] {
                        field.depth += 1;
                    }
                }
                if is_del {
                    del_depth += 1;
                }
                if !hyperlink_stack.is_empty() {
                    let skip = usize::from(started_hyperlink);
                    let len = hyperlink_stack.len();
                    for (_, link) in &mut hyperlink_stack[..len - skip] {
                        link.depth += 1;
                    }
                }
                tag_stack.push(el.name.local.to_owned());
            }
        }
    }

    if let Some(ctx) = body_ctx.as_deref_mut() {
        for (target, text) in hyperlink_slots.into_iter().flatten() {
            ctx.link_counter += 1;
            let source_path = format!("/word/document.xml::link[{}]", ctx.link_counter);
            ctx.links.push(Hyperlink {
                id: ctx.source.object_id("lnk", &source_path),
                text,
                is_external: !target.starts_with('#'),
                target,
                page: None,
                bbox: None,
                anchor_path: Some(base_path.to_owned()),
                source: SourceSpan::new(source_path),
            });
        }
    }

    let mut trailing_page_break = false;
    if texts.len() > 1 && texts.last().is_some_and(|text| text.trim().is_empty()) {
        texts.pop();
        trailing_page_break = true;
    }
    if run_segments.len() > 1
        && run_segments
            .last()
            .is_some_and(|segment| segment.iter().all(|run| run.text.trim().is_empty()))
    {
        run_segments.pop();
    }

    let style_id = props.style_id;
    let effective_style_id = style_id.as_deref().or(defaults.style_id.as_deref());
    let mut block_format = defaults.paragraph_format;
    let mut paragraph_flags_state = defaults.layout_flags;
    let mut base_run_format = defaults.run_format.clone();
    if let Some(resolved) = effective_style_id.and_then(|id| styles.get(id)) {
        merge_paragraph_format(&mut block_format, &resolved.paragraph_format);
        paragraph_flags_state.merge(resolved.layout_flags);
        merge_run_format(&mut base_run_format, &resolved.run_format);
    }
    merge_paragraph_format(&mut block_format, &props.paragraph_format);
    paragraph_flags_state.merge(props.layout_flags);
    let paragraph_flags = paragraph_flags_state.resolve();

    let heading_level = match props.outline_level {
        Some(level) => Some(level),
        None => styles.heading_level(style_id.as_deref()),
    };
    let inherited_numbering = style_id
        .as_deref()
        .and_then(|id| styles.get(id))
        .and_then(|s| s.numbering.clone());
    let list_reference = merge_numbering(props.numbering, inherited_numbering);
    let mut local_warnings = Vec::new();
    let list = resolve_list_marker(list_reference, numbering, &mut local_warnings);
    if let Some(list) = &list
        && let Some(level) = numbering
            .levels
            .get(&(list.numbering_id.clone(), list.level))
    {
        let mut format = level.paragraph_format;
        merge_paragraph_format(&mut format, &block_format);
        block_format = format;
    }

    let unsupported: Vec<String> = unknown.into_iter().collect();
    let segment_count = texts.len();
    let last_segment = segment_count.saturating_sub(1);
    let mut blocks = Vec::with_capacity(segment_count);

    for (segment_index, text) in texts.into_iter().enumerate() {
        *reading_order = reading_order.checked_add(1).ok_or_else(block_count_error)?;
        let source_path = if segment_index == 0 {
            base_path.to_owned()
        } else {
            let part = segment_index + 1;
            format!("{base_path}::part[{part}]")
        };
        let mut flags = paragraph_flags;
        if segment_index > 0 || leading_page_break {
            flags.page_break_before = true;
        }
        if segment_index == last_segment && trailing_page_break {
            flags.break_after = true;
        }

        let inline_runs = run_segments
            .get(segment_index)
            .map(|raw_runs| {
                raw_runs
                    .iter()
                    .map(|raw| {
                        let mut format = base_run_format.clone();
                        if let Some(r_style) = raw.r_style.as_deref()
                            && let Some(resolved) = styles.get(r_style)
                        {
                            merge_run_format(&mut format, &resolved.run_format);
                        }
                        merge_run_format(&mut format, &raw.direct_format);
                        InlineRun {
                            text: raw.text.clone(),
                            format,
                            source: SourceSpan::new(format!("{base_path}/{}", raw.source_suffix)),
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let (kind, prefix, content) = if let Some(level) = heading_level {
            (
                BlockKind::Heading,
                "h",
                BlockContent::Heading(HeadingBlock {
                    level,
                    text,
                    style_id: style_id.clone(),
                }),
            )
        } else if let Some(list) = &list {
            (
                BlockKind::ListItem,
                "li",
                BlockContent::ListItem(ListItemBlock {
                    numbering_id: Some(list.numbering_id.clone()),
                    marker_format: list.format_properties.clone(),
                    level: list.level,
                    marker: list.pattern.clone(),
                    format: list.format.clone(),
                    pattern: list.pattern.clone(),
                    ordered: list.ordered,
                    text,
                    style_id: style_id.clone(),
                }),
            )
        } else {
            (
                BlockKind::Paragraph,
                "p",
                BlockContent::Paragraph(ParagraphBlock {
                    text,
                    style_id: style_id.clone(),
                }),
            )
        };

        let id = source.object_id(prefix, &source_path);
        if segment_index == 0 {
            warn_unsupported_run_content(&unsupported, &id, &mut local_warnings);
        }

        blocks.push(Block {
            id,
            kind,
            page: None,
            bbox: None,
            z_index: 0,
            reading_order: *reading_order,
            source: SourceSpan::new(source_path),
            confidence: 1.0,
            flags,
            format: block_format,
            continuations: Vec::new(),
            inline_runs,
            content,
        });
    }

    if let Some(ctx) = body_ctx
        && !drawings.is_empty()
    {
        let figures = finalize_figures(drawings, ctx, reading_order)?;
        blocks.extend(figures);
    }

    Ok(StreamedParagraph {
        blocks,
        warnings: local_warnings,
        section_spec,
    })
}

fn warn_unsupported_run_content(
    unknown: &[String],
    block_id: &ObjectId,
    warnings: &mut Vec<Diagnostic>,
) {
    if !unknown.is_empty() {
        warnings.push(Diagnostic {
            code: "DOCX_RUN_ELEMENT_UNSUPPORTED".to_owned(),
            severity: DiagnosticSeverity::Warning,
            message: format!(
                "paragraph contains run content that was not interpreted: {}",
                unknown.join(", ")
            ),
            effect: "the paragraph text may be incomplete because run content was not extracted"
                .to_owned(),
            object: Some(block_id.clone()),
            page: None,
            occurrences: None,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_table_at(
    reader: &mut XmlReader<'_>,
    is_empty: bool,
    source_path: String,
    source: &DocumentSource,
    depth: usize,
    context: &TableContext<'_>,
    mut header_state: Option<&mut HeaderFieldState>,
    warnings: &mut Vec<Diagnostic>,
    rounded_measures: &mut usize,
    insertions: &mut usize,
    deletions: &mut usize,
) -> Result<(ObjectId, TableBlock, SourceSpan), DocsightError> {
    if depth > MAX_TABLE_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "nested table depth".to_owned(),
            limit: MAX_TABLE_DEPTH as u64,
        });
    }
    let mut cells: Vec<TableCell> = Vec::new();
    let mut cell_patches: Vec<CellFormatPatch> = Vec::new();
    let mut active_merges: BTreeMap<u32, usize> = BTreeMap::new();
    let mut rows = 0_u32;
    let mut columns = 0_u32;
    let mut header_rows = 0_u32;
    let mut column_widths_pt: Option<Vec<f32>> = None;
    let mut table_patch = CellFormatPatch::default();
    let mut table_style_id: Option<String> = None;

    if !is_empty {
        let mut row_offset = 0_usize;
        loop {
            let (el, child_empty) = match reader.next_event()? {
                XmlEvent::Start(el) => (el, false),
                XmlEvent::Empty(el) => (el, true),
                XmlEvent::End { .. } => break,
                XmlEvent::Text(_) => continue,
                XmlEvent::Eof => {
                    return Err(DocsightError::MalformedDocument {
                        message: "invalid OOXML: unclosed tbl element".to_owned(),
                    });
                }
            };
            *rounded_measures += count_element_rounded_measures(&el);
            count_tracked_change(&el, insertions, deletions);

            if el.has_name(W_NS, "tblPr") {
                let table_props = stream_cell_format_patch(reader, child_empty, rounded_measures)?;
                table_patch = table_props.patch;
                table_style_id = table_props.tbl_style;
            } else if el.has_name(W_NS, "tblGrid") {
                column_widths_pt = Some(stream_table_grid_widths(
                    reader,
                    child_empty,
                    rounded_measures,
                )?);
            } else if el.has_name(W_NS, "tr") {
                let row = u32::try_from(row_offset).map_err(|_| table_size_error())?;
                row_offset += 1;
                let row_number = row.checked_add(1).ok_or_else(table_size_error)?;
                rows = row_number;
                let mut column = 0_u32;
                let mut next_merges = BTreeMap::new();
                let mut extended = BTreeSet::new();
                let mut row_is_header = false;
                if !child_empty {
                    loop {
                        let (row_el, row_el_empty) = match reader.next_event()? {
                            XmlEvent::Start(el) => (el, false),
                            XmlEvent::Empty(el) => (el, true),
                            XmlEvent::End { .. } => break,
                            XmlEvent::Text(_) => continue,
                            XmlEvent::Eof => {
                                return Err(DocsightError::MalformedDocument {
                                    message: "invalid OOXML: unclosed tr element".to_owned(),
                                });
                            }
                        };
                        *rounded_measures += count_element_rounded_measures(&row_el);
                        count_tracked_change(&row_el, insertions, deletions);
                        if row_el.has_name(W_NS, "trPr") {
                            let tr_props =
                                stream_cell_format_patch(reader, row_el_empty, rounded_measures)?;
                            row_is_header |= tr_props.is_header;
                        } else if row_el.has_name(W_NS, "tc") {
                            let mut cell_patch = CellFormatPatch::default();
                            let mut column_span = 1_u32;
                            let mut merge: Option<String> = None;
                            let mut cell_blocks = Vec::new();
                            let mut paragraph_index = 0_u32;
                            let mut nested_table_index = 0_u32;
                            let mut order = 0_u32;
                            let provisional_column_number =
                                column.checked_add(1).ok_or_else(table_size_error)?;
                            let cell_source = format!(
                                "{source_path}/tr[{row_number}]/tc[{provisional_column_number}]"
                            );
                            if !row_el_empty {
                                loop {
                                    let (tc_el, tc_el_empty) = match reader.next_event()? {
                                        XmlEvent::Start(el) => (el, false),
                                        XmlEvent::Empty(el) => (el, true),
                                        XmlEvent::End { .. } => break,
                                        XmlEvent::Text(_) => continue,
                                        XmlEvent::Eof => {
                                            return Err(DocsightError::MalformedDocument {
                                                message: "invalid OOXML: unclosed tc element"
                                                    .to_owned(),
                                            });
                                        }
                                    };
                                    *rounded_measures += count_element_rounded_measures(&tc_el);
                                    count_tracked_change(&tc_el, insertions, deletions);
                                    if tc_el.has_name(W_NS, "tcPr") {
                                        let tc_props = stream_cell_format_patch(
                                            reader,
                                            tc_el_empty,
                                            rounded_measures,
                                        )?;
                                        cell_patch = tc_props.patch;
                                        row_is_header |= tc_props.is_header;
                                        if let Some(span) = tc_props.grid_span {
                                            column_span = span;
                                        }
                                        if let Some(vm) = tc_props.v_merge {
                                            merge = vm;
                                        }
                                    } else if tc_el.has_name(W_NS, "tbl") {
                                        nested_table_index += 1;
                                        let (id, nested_table, span) = stream_table_at(
                                            reader,
                                            tc_el_empty,
                                            format!("{cell_source}/tbl[{nested_table_index}]"),
                                            source,
                                            depth + 1,
                                            context,
                                            header_state.as_deref_mut(),
                                            warnings,
                                            rounded_measures,
                                            insertions,
                                            deletions,
                                        )?;
                                        order += 1;
                                        cell_blocks.push(Block {
                                            id,
                                            kind: BlockKind::Table,
                                            page: None,
                                            bbox: None,
                                            z_index: 0,
                                            reading_order: order,
                                            source: span,
                                            confidence: 1.0,
                                            flags: LayoutFlags::default(),
                                            format: ParagraphFormat::default(),
                                            continuations: Vec::new(),
                                            inline_runs: Vec::new(),
                                            content: BlockContent::Table(nested_table),
                                        });
                                    } else if tc_el.has_name(W_NS, "p") {
                                        paragraph_index += 1;
                                        let path = format!("{cell_source}/p[{paragraph_index}]");
                                        let (mut parsed, p_warnings) =
                                            if let Some(hstate) = header_state.as_deref_mut() {
                                                order += 1;
                                                (
                                                    vec![stream_header_paragraph(
                                                        reader,
                                                        tc_el_empty,
                                                        path.clone(),
                                                        order,
                                                        source,
                                                        context.styles,
                                                        context.defaults,
                                                        hstate,
                                                        rounded_measures,
                                                    )?],
                                                    Vec::new(),
                                                )
                                            } else {
                                                let streamed = stream_paragraph(
                                                    reader,
                                                    tc_el_empty,
                                                    &path,
                                                    source,
                                                    context.styles,
                                                    context.defaults,
                                                    context.numbering,
                                                    &mut order,
                                                    None,
                                                    rounded_measures,
                                                    insertions,
                                                    deletions,
                                                )?;
                                                (streamed.blocks, streamed.warnings)
                                            };
                                        let mut id_map = BTreeMap::new();
                                        for (segment, block) in parsed.iter_mut().enumerate() {
                                            let original_id = block.id.clone();
                                            let path = if segment == 0 {
                                                path.clone()
                                            } else {
                                                format!("{path}::part[{}]", segment + 1)
                                            };
                                            block.source = SourceSpan::new(path.clone());
                                            let rewritten_id = source.object_id("p", &path);
                                            block.id = rewritten_id.clone();
                                            id_map.insert(original_id, rewritten_id);
                                            for run in &mut block.inline_runs {
                                                run.source = block.source.clone();
                                            }
                                        }
                                        for mut warning in p_warnings {
                                            if let Some(object) = warning.object.take() {
                                                warning.object = Some(
                                                    id_map.get(&object).cloned().unwrap_or(object),
                                                );
                                            }
                                            warnings.push(warning);
                                        }
                                        cell_blocks.extend(parsed);
                                    } else if !tc_el_empty {
                                        let _ = stream_unknown_children(
                                            reader,
                                            rounded_measures,
                                            insertions,
                                            deletions,
                                        )?;
                                    }
                                }
                            }
                            let column_end = column
                                .checked_add(column_span)
                                .ok_or_else(table_size_error)?;
                            let text = cell_blocks
                                .iter()
                                .map(Block::text)
                                .filter(|text| !text.is_empty())
                                .collect::<Vec<_>>()
                                .join("\n");
                            match merge.as_deref() {
                                Some("continue") => {
                                    let cell_index = active_merges
                                        .get(&column)
                                        .copied()
                                        .ok_or_else(|| DocsightError::MalformedDocument {
                                            message: format!(
                                                "vertical merge has no restart at {cell_source}"
                                            ),
                                        })?;
                                    if extended.insert(cell_index) {
                                        cells[cell_index].row_span = cells[cell_index]
                                            .row_span
                                            .checked_add(1)
                                            .ok_or_else(table_size_error)?;
                                        if !text.is_empty() {
                                            if !cells[cell_index].text.is_empty() {
                                                cells[cell_index].text.push('\n');
                                            }
                                            cells[cell_index].text.push_str(&text);
                                        }
                                        cells[cell_index].blocks.extend(cell_blocks);
                                    }
                                    for merged_column in column..column_end {
                                        next_merges.insert(merged_column, cell_index);
                                    }
                                }
                                Some("restart") | None => {
                                    let cell_index = cells.len();
                                    cell_patches.push(cell_patch);
                                    cells.push(TableCell {
                                        id: source.object_id("cell", &cell_source),
                                        row,
                                        column,
                                        row_span: 1,
                                        column_span,
                                        bbox: None,
                                        page: None,
                                        continuations: Vec::new(),
                                        format: Default::default(),
                                        text,
                                        blocks: cell_blocks,
                                        source: SourceSpan::new(cell_source),
                                    });
                                    if merge.as_deref() == Some("restart") {
                                        for merged_column in column..column_end {
                                            next_merges.insert(merged_column, cell_index);
                                        }
                                    }
                                }
                                Some(value) => {
                                    return Err(DocsightError::MalformedDocument {
                                        message: format!(
                                            "invalid vertical merge value at {cell_source}: {value}"
                                        ),
                                    });
                                }
                            }
                            column = column_end;
                        } else if !row_el_empty {
                            let _ = stream_unknown_children(
                                reader,
                                rounded_measures,
                                insertions,
                                deletions,
                            )?;
                        }
                    }
                }
                if row_is_header {
                    header_rows = header_rows.checked_add(1).ok_or_else(table_size_error)?;
                }
                columns = columns.max(column);
                active_merges = next_merges;
            } else if !child_empty {
                let _ = stream_unknown_children(reader, rounded_measures, insertions, deletions)?;
            }
        }
    }

    let style_patches = table_style_id
        .as_deref()
        .and_then(|id| context.styles.get(id))
        .map(|s| s.cell_format_chain.as_slice())
        .unwrap_or(&[]);
    for (cell, patch) in cells.iter_mut().zip(cell_patches) {
        for style_patch in style_patches {
            apply_cell_patch(
                &mut cell.format,
                style_patch,
                cell.row,
                cell.column,
                cell.row_span,
                cell.column_span,
                rows,
                columns,
            );
        }
        apply_cell_patch(
            &mut cell.format,
            &table_patch,
            cell.row,
            cell.column,
            cell.row_span,
            cell.column_span,
            rows,
            columns,
        );
        apply_cell_patch(
            &mut cell.format,
            &patch,
            cell.row,
            cell.column,
            cell.row_span,
            cell.column_span,
            rows,
            columns,
        );
    }

    let id = source.object_id("tbl", &source_path);
    let span = SourceSpan::new(source_path);
    Ok((
        id,
        TableBlock {
            rows,
            columns,
            header_rows,
            cells,
            column_widths_pt,
            detector: None,
        },
        span,
    ))
}

fn stream_table_grid_widths(
    reader: &mut XmlReader<'_>,
    is_empty: bool,
    rounded_measures: &mut usize,
) -> Result<Vec<f32>, DocsightError> {
    let mut widths = Vec::new();
    if !is_empty {
        let mut depth = 1_usize;
        loop {
            let (el, child_empty) = match reader.next_event()? {
                XmlEvent::Start(el) => (el, false),
                XmlEvent::Empty(el) => (el, true),
                XmlEvent::End { .. } => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    continue;
                }
                XmlEvent::Text(_) => continue,
                XmlEvent::Eof => {
                    return Err(DocsightError::MalformedDocument {
                        message: "invalid OOXML: unclosed tblGrid element".to_owned(),
                    });
                }
            };
            *rounded_measures += count_element_rounded_measures(&el);
            if depth == 1 && el.has_name(W_NS, "gridCol") {
                let value = el
                    .attr(W_NS, "w")
                    .ok_or_else(|| DocsightError::MalformedDocument {
                        message: "table grid column has no width".to_owned(),
                    })?;
                let width = twips_to_points(value, "table grid column width")?;
                if width <= 0.0 {
                    return Err(DocsightError::MalformedDocument {
                        message: "table grid column width must be positive".to_owned(),
                    });
                }
                widths.push(width);
            }
            if !child_empty {
                depth += 1;
            }
        }
    }
    if widths.is_empty() {
        return Err(DocsightError::MalformedDocument {
            message: "explicit table grid has no columns".to_owned(),
        });
    }
    Ok(widths)
}

fn parse_header_footer_once(
    xml: &str,
    part: &str,
    source: &DocumentSource,
    styles: &ResolvedStyles,
    defaults: &ParagraphDefaults,
    warnings: &mut Vec<Diagnostic>,
) -> Result<ParsedHeaderFooter, DocsightError> {
    let mut reader = XmlReader::new(xml);
    let mut hstate = HeaderFieldState {
        fields: Vec::new(),
        cached_fields: BTreeSet::new(),
        paragraph_texts: Vec::new(),
    };
    let numbering = NumberingDefinitions::default();
    let table_ctx = TableContext {
        styles,
        defaults,
        numbering: &numbering,
    };
    let mut blocks = Vec::new();
    let mut paragraph_index = 0_u32;
    let mut table_index = 0_u32;
    let mut dummy_rounded = 0_usize;
    let mut dummy_ins = 0_usize;
    let mut dummy_del = 0_usize;

    let root_empty = match reader.next_event()? {
        XmlEvent::Start(_) => false,
        XmlEvent::Empty(_) => true,
        XmlEvent::Eof => {
            return Err(DocsightError::MalformedDocument {
                message: format!("header or footer {part} is empty"),
            });
        }
        _ => {
            return Err(DocsightError::MalformedDocument {
                message: format!("header or footer {part} has invalid root"),
            });
        }
    };

    if !root_empty {
        stream_header_container(
            &mut reader,
            part,
            source,
            &table_ctx,
            &mut hstate,
            &mut blocks,
            &mut paragraph_index,
            &mut table_index,
            warnings,
            &mut dummy_rounded,
            &mut dummy_ins,
            &mut dummy_del,
        )?;
    }

    if !hstate.fields.is_empty() {
        return Err(DocsightError::MalformedDocument {
            message: "header or footer contains an unterminated field".to_owned(),
        });
    }

    Ok(ParsedHeaderFooter {
        text: hstate.paragraph_texts.join("\n"),
        cached_fields: hstate.cached_fields,
        blocks,
    })
}

#[allow(clippy::too_many_arguments)]
fn stream_header_container(
    reader: &mut XmlReader<'_>,
    part: &str,
    source: &DocumentSource,
    table_ctx: &TableContext<'_>,
    hstate: &mut HeaderFieldState,
    blocks: &mut Vec<Block>,
    paragraph_index: &mut u32,
    table_index: &mut u32,
    warnings: &mut Vec<Diagnostic>,
    dummy_rounded: &mut usize,
    dummy_ins: &mut usize,
    dummy_del: &mut usize,
) -> Result<(), DocsightError> {
    loop {
        let (el, is_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { .. } => return Ok(()),
            XmlEvent::Text(_) => continue,
            XmlEvent::Eof => {
                return Err(DocsightError::MalformedDocument {
                    message: format!("header or footer {part} is unclosed"),
                });
            }
        };
        if el.has_name(W_NS, "sdt") {
            if !is_empty {
                stream_header_sdt(
                    reader,
                    part,
                    source,
                    table_ctx,
                    hstate,
                    blocks,
                    paragraph_index,
                    table_index,
                    warnings,
                    dummy_rounded,
                    dummy_ins,
                    dummy_del,
                )?;
            } else {
                return Err(DocsightError::MalformedDocument {
                    message: format!("header/footer content control has no sdtContent in {part}"),
                });
            }
        } else if el.has_name(W_NS, "p") {
            let order = u32::try_from(blocks.len() + 1).map_err(|_| block_count_error())?;
            *paragraph_index += 1;
            blocks.push(stream_header_paragraph(
                reader,
                is_empty,
                format!("{part}::p[{paragraph_index}]"),
                order,
                source,
                table_ctx.styles,
                table_ctx.defaults,
                hstate,
                dummy_rounded,
            )?);
        } else if el.has_name(W_NS, "tbl") {
            let order = u32::try_from(blocks.len() + 1).map_err(|_| block_count_error())?;
            *table_index += 1;
            let (id, table, span) = stream_table_at(
                reader,
                is_empty,
                format!("{part}::tbl[{table_index}]"),
                source,
                0,
                table_ctx,
                Some(hstate),
                warnings,
                dummy_rounded,
                dummy_ins,
                dummy_del,
            )?;
            blocks.push(Block {
                id,
                kind: BlockKind::Table,
                page: None,
                bbox: None,
                z_index: 0,
                reading_order: order,
                source: span,
                confidence: 1.0,
                flags: LayoutFlags::default(),
                format: ParagraphFormat::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Table(table),
            });
        } else {
            return Err(DocsightError::UnsupportedFeature {
                feature: format!("header/footer element {} in {part}", el.name.local),
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_header_sdt(
    reader: &mut XmlReader<'_>,
    part: &str,
    source: &DocumentSource,
    table_ctx: &TableContext<'_>,
    hstate: &mut HeaderFieldState,
    blocks: &mut Vec<Block>,
    paragraph_index: &mut u32,
    table_index: &mut u32,
    warnings: &mut Vec<Diagnostic>,
    dummy_rounded: &mut usize,
    dummy_ins: &mut usize,
    dummy_del: &mut usize,
) -> Result<(), DocsightError> {
    let mut saw_content = false;
    loop {
        let (el, is_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { .. } => {
                if !saw_content {
                    return Err(DocsightError::MalformedDocument {
                        message: format!(
                            "header/footer content control has no sdtContent in {part}"
                        ),
                    });
                }
                return Ok(());
            }
            XmlEvent::Text(_) => continue,
            XmlEvent::Eof => {
                return Err(DocsightError::MalformedDocument {
                    message: format!("unclosed header/footer content control in {part}"),
                });
            }
        };
        if el.has_name(W_NS, "dataBinding") {
            return Err(DocsightError::UnsupportedFeature {
                feature: format!("bound header/footer content control in {part}"),
            });
        }
        if el.has_name(W_NS, "sdtContent") {
            saw_content = true;
            if !is_empty {
                stream_header_container(
                    reader,
                    part,
                    source,
                    table_ctx,
                    hstate,
                    blocks,
                    paragraph_index,
                    table_index,
                    warnings,
                    dummy_rounded,
                    dummy_ins,
                    dummy_del,
                )?;
            }
        } else if !is_empty {
            scan_for_data_binding(reader, part)?;
        }
    }
}

fn scan_for_data_binding(reader: &mut XmlReader<'_>, part: &str) -> Result<(), DocsightError> {
    let mut depth = 1_usize;
    loop {
        match reader.next_event()? {
            XmlEvent::Start(el) => {
                if el.has_name(W_NS, "dataBinding") {
                    return Err(DocsightError::UnsupportedFeature {
                        feature: format!("bound header/footer content control in {part}"),
                    });
                }
                depth += 1;
            }
            XmlEvent::Empty(el) => {
                if el.has_name(W_NS, "dataBinding") {
                    return Err(DocsightError::UnsupportedFeature {
                        feature: format!("bound header/footer content control in {part}"),
                    });
                }
            }
            XmlEvent::End { .. } => {
                depth -= 1;
                if depth == 0 {
                    return Ok(());
                }
            }
            XmlEvent::Text(_) => {}
            XmlEvent::Eof => {
                return Err(DocsightError::MalformedDocument {
                    message: format!("unclosed header/footer sdt child in {part}"),
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_header_paragraph(
    reader: &mut XmlReader<'_>,
    is_empty: bool,
    path: String,
    order: u32,
    source: &DocumentSource,
    styles: &ResolvedStyles,
    defaults: &ParagraphDefaults,
    hstate: &mut HeaderFieldState,
    rounded_measures: &mut usize,
) -> Result<Block, DocsightError> {
    let mut props = ParagraphProps::default();
    let mut tokens: Vec<(usize, RunFormat, String)> = Vec::new();
    let mut paragraph_text = String::new();
    let mut active_run: Option<(usize, RunFormat, String)> = None;
    let mut active_run_depth = 0_usize;
    let mut del_depth = 0_usize;
    let mut fld_skip_depth = 0_usize;
    let mut in_t = false;
    let mut in_instr = false;
    let mut p_depth = 0_usize;

    if !is_empty {
        loop {
            let (el, child_empty) = match reader.next_event()? {
                XmlEvent::Start(el) => (el, false),
                XmlEvent::Empty(el) => (el, true),
                XmlEvent::Text(chunk) => {
                    if del_depth == 0 && fld_skip_depth == 0 {
                        if in_instr
                            && let Some(field) = hstate.fields.last_mut()
                            && field.phase == crate::sections::FieldPhase::Instruction
                        {
                            field.instruction.push_str(&chunk);
                        } else if in_t && !suppresses_text(&hstate.fields) {
                            paragraph_text.push_str(&chunk);
                            if let Some((_, _, buf)) = active_run.as_mut() {
                                buf.push_str(&chunk);
                            } else {
                                tokens.push((0, RunFormat::default(), chunk.into_owned()));
                            }
                        }
                    }
                    continue;
                }
                XmlEvent::End { name, .. } => {
                    if p_depth == 0 {
                        break;
                    }
                    p_depth -= 1;
                    if name.has_name(W_NS, "t") {
                        in_t = false;
                    }
                    if name.has_name(W_NS, "instrText") {
                        in_instr = false;
                    }
                    if name.has_name(W_NS, "del") && del_depth > 0 {
                        del_depth -= 1;
                    }
                    if fld_skip_depth > 0 && name.has_name(W_NS, "fldSimple") {
                        fld_skip_depth -= 1;
                    }
                    if active_run_depth > 0 {
                        active_run_depth -= 1;
                        if active_run_depth == 0
                            && let Some((pos, fmt, buf)) = active_run.take()
                            && !buf.is_empty()
                        {
                            tokens.push((pos, fmt, buf));
                        }
                    }
                    continue;
                }
                XmlEvent::Eof => {
                    return Err(DocsightError::MalformedDocument {
                        message: format!("unclosed header/footer paragraph in {path}"),
                    });
                }
            };

            if p_depth == 0 && el.has_name(W_NS, "pPr") {
                let (p_props, _) =
                    stream_paragraph_properties(reader, child_empty, false, rounded_measures)?;
                props = p_props;
                continue;
            }
            if active_run_depth == 1 && el.has_name(W_NS, "rPr") {
                let (_, fmt) = stream_run_properties(reader, child_empty, rounded_measures)?;
                if let Some((_, run_fmt, _)) = active_run.as_mut() {
                    *run_fmt = fmt;
                }
                continue;
            }

            let enters_del = el.has_name(W_NS, "del");
            let enters_placeholder_fld = el.has_name(W_NS, "fldSimple")
                && crate::sections::field_placeholder(el.attr(W_NS, "instr").unwrap_or_default())
                    .is_some();

            let mut started_run = false;
            if del_depth == 0 && fld_skip_depth == 0 {
                let previous_len = paragraph_text.len();
                match el.name.local {
                    "r" if el.name.namespace.as_deref() == Some(W_NS) && active_run_depth == 0 => {
                        if !child_empty {
                            active_run = Some((el.start, RunFormat::default(), String::new()));
                            active_run_depth = 1;
                            started_run = true;
                        }
                    }
                    "fldSimple" if el.name.namespace.as_deref() == Some(W_NS) => {
                        let instruction = el.attr(W_NS, "instr").unwrap_or_default();
                        match crate::sections::field_placeholder(instruction) {
                            Some(placeholder) => paragraph_text.push_str(placeholder),
                            None => {
                                if let Some(keyword) = instruction.split_whitespace().next() {
                                    hstate.cached_fields.insert(keyword.to_ascii_uppercase());
                                }
                            }
                        }
                    }
                    "fldChar" if el.name.namespace.as_deref() == Some(W_NS) => {
                        handle_field_character(
                            &el,
                            &mut hstate.fields,
                            &mut hstate.cached_fields,
                            &mut paragraph_text,
                        )?;
                    }
                    "instrText" if el.name.namespace.as_deref() == Some(W_NS) => {
                        if !child_empty {
                            in_instr = true;
                        }
                    }
                    "t" if el.name.namespace.as_deref() == Some(W_NS) => {
                        if !child_empty {
                            in_t = true;
                        }
                    }
                    "tab"
                        if el.name.namespace.as_deref() == Some(W_NS)
                            && !suppresses_text(&hstate.fields) =>
                    {
                        paragraph_text.push('\t');
                    }
                    "br" | "cr"
                        if el.name.namespace.as_deref() == Some(W_NS)
                            && !suppresses_text(&hstate.fields) =>
                    {
                        paragraph_text.push('\n');
                    }
                    _ => {}
                }
                if paragraph_text.len() > previous_len {
                    let added = paragraph_text[previous_len..].to_owned();
                    if let Some((_, _, buf)) = active_run.as_mut() {
                        buf.push_str(&added);
                    } else {
                        tokens.push((el.start, RunFormat::default(), added));
                    }
                }
            }

            if !child_empty {
                p_depth += 1;
                if active_run_depth > 0 && !started_run {
                    active_run_depth += 1;
                }
                if enters_del {
                    del_depth += 1;
                }
                if enters_placeholder_fld || (fld_skip_depth > 0 && el.has_name(W_NS, "fldSimple"))
                {
                    fld_skip_depth += 1;
                }
            }
        }
    }

    hstate.paragraph_texts.push(paragraph_text);

    let style_id = props.style_id.or_else(|| defaults.style_id.clone());
    let mut base_run_format = defaults.run_format.clone();
    let mut paragraph_flags_state = defaults.layout_flags;
    let mut block_format = defaults.paragraph_format;
    if let Some(style) = style_id.as_deref().and_then(|id| styles.get(id)) {
        merge_run_format(&mut base_run_format, &style.run_format);
        paragraph_flags_state.merge(style.layout_flags);
        merge_paragraph_format(&mut block_format, &style.paragraph_format);
    }
    paragraph_flags_state.merge(props.layout_flags);
    merge_paragraph_format(&mut block_format, &props.paragraph_format);

    let runs: Vec<InlineRun> = tokens
        .into_iter()
        .map(|(position, direct, text)| {
            let mut format = base_run_format.clone();
            merge_run_format(&mut format, &direct);
            InlineRun {
                text,
                format,
                source: SourceSpan::new(format!("{path}/r@{position}")),
            }
        })
        .collect();
    let text = runs.iter().map(|run| run.text.as_str()).collect::<String>();

    Ok(Block {
        id: source.object_id("hdrp", &path),
        kind: BlockKind::Paragraph,
        page: None,
        bbox: None,
        z_index: 0,
        reading_order: order,
        source: SourceSpan::new(path),
        confidence: 1.0,
        flags: paragraph_flags_state.resolve(),
        format: block_format,
        continuations: Vec::new(),
        inline_runs: runs,
        content: BlockContent::Paragraph(ParagraphBlock { text, style_id }),
    })
}

fn table_size_error() -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "table dimensions".to_owned(),
        limit: u32::MAX as u64,
    }
}

fn block_count_error() -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "DOCX block count".to_owned(),
        limit: u32::MAX as u64,
    }
}

#[cfg(test)]
mod path_tests {
    use super::normalize_internal_target;

    #[test]
    fn normalizes_internal_targets_relative_to_source_dir() {
        assert_eq!(
            normalize_internal_target("word", "media/diagram.png").as_deref(),
            Some("word/media/diagram.png")
        );
        assert_eq!(
            normalize_internal_target("word/header", "../media/logo.png").as_deref(),
            Some("word/media/logo.png")
        );
        assert_eq!(
            normalize_internal_target("word", "/media/root.png").as_deref(),
            Some("media/root.png")
        );
        assert_eq!(
            normalize_internal_target("", "word/document.xml").as_deref(),
            Some("word/document.xml")
        );
        assert_eq!(
            normalize_internal_target("word", "media/my%20image.png").as_deref(),
            Some("word/media/my%20image.png")
        );
        assert_eq!(normalize_internal_target("word", "../../outside.xml"), None);
        assert_eq!(
            normalize_internal_target("word", "%2e%2e/outside.xml"),
            None
        );
        assert_eq!(
            normalize_internal_target("word", "%252e%252e/outside.xml"),
            None
        );
        assert_eq!(normalize_internal_target("word", "media%2flogo.png"), None);
        assert_eq!(normalize_internal_target("word", "media%5clogo.png"), None);
        assert_eq!(
            normalize_internal_target("word", "media%255clogo.png"),
            None
        );
        assert_eq!(normalize_internal_target("word", "media/a\x00b.png"), None);
        assert_eq!(normalize_internal_target("word", "media/a\x01b.png"), None);
        assert_eq!(normalize_internal_target("word", "media/a\x7fb.png"), None);
        assert_eq!(
            normalize_internal_target("word", "media/cafe\u{0301}.png"),
            None
        );
    }
}
