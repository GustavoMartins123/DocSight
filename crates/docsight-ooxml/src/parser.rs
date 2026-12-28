use crate::package::{
    DocxArchive, MediaPolicy, contains_encoded_path_syntax, has_forbidden_path_chars, part_dir,
};
use crate::sections::{
    FieldPhase, OpenField, ParsedHeaderFooter, SectionLocation, SectionSpec, build_section,
    defaulted_section, even_and_odd_headers, field_placeholder, handle_field_character,
    stream_section_spec, suppresses_text,
};
use crate::theme::{Theme, parse_custom_properties, parse_font_table, parse_theme};
use crate::xml_stream::{StartElement, XmlEvent, XmlReader};
use docsight_core::{
    Block, BlockContent, BlockKind, Bookmark, CellBorder, CellFormat, Comment, CustomXmlPart,
    Diagnostic, DiagnosticSeverity, DocsightError, Document, DocumentFormat, DocumentMetadata,
    DocumentSource, FigureBlock, FloatingAnchor, FloatingWrap, HeaderWatermark, HeadingBlock,
    Hyperlink, InlineRun, IrVersion, LayoutFlags, ListItemBlock, NoteBlock, NoteKind, ObjectId,
    ParagraphBlock, ParagraphFormat, Resource, ResourceKind, RowHeight, RunFormat, Section,
    ShapeBlock, SourceSpan, Style, TabAlignment, TabStop, TableBlock, TableCell, TextAlignment,
    TrackedChangeKind, TrackedChangeRecord, TrackedChanges, UnknownBlock, VerticalAlignment,
    validate_canonical,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::BufRead;
use std::sync::Arc;

const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const DC_NS: &str = "http://purl.org/dc/elements/1.1/";
const EXTENDED_PROPERTIES_NS: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/extended-properties";
const R_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const VML_NS: &str = "urn:schemas-microsoft-com:vml";
const O_NS: &str = "urn:schemas-microsoft-com:office:office";
const A_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const PIC_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/picture";
const WP_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing";
const WPS_NS: &str = "http://schemas.microsoft.com/office/word/2010/wordprocessingShape";
const MC_NS: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";
pub const MAX_STYLE_DEPTH: usize = 64;
pub const MAX_TABLE_DEPTH: usize = 32;
pub const MAX_TEXTBOX_DEPTH: usize = 8;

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
    "AlternateContent",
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
    "AlternateContent",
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
    "sdt",
    "sdtContent",
    "customXml",
];

#[derive(Clone, Debug, Default)]
struct CellFormatPatch {
    padding: [Option<f32>; 4],
    fill: Option<u32>,
    borders: [Option<Option<CellBorder>>; 6],
    vertical_alignment: Option<VerticalAlignment>,
}

impl CellFormatPatch {
    fn is_empty(&self) -> bool {
        self.padding.iter().all(Option::is_none)
            && self.fill.is_none()
            && self.borders.iter().all(Option::is_none)
            && self.vertical_alignment.is_none()
    }
}

#[derive(Clone, Copy, Debug)]
struct TableLook {
    first_row: bool,
    last_row: bool,
    first_col: bool,
    last_col: bool,
    h_band: bool,
    v_band: bool,
}

impl Default for TableLook {
    fn default() -> Self {
        Self {
            first_row: true,
            last_row: false,
            first_col: true,
            last_col: false,
            h_band: true,
            v_band: false,
        }
    }
}

impl TableLook {
    fn from_element(el: &StartElement) -> Self {
        let mut look = Self::default();
        if let Some(hex) = el.attr(W_NS, "val")
            && let Ok(bits) = u16::from_str_radix(hex.trim(), 16)
        {
            look.first_row = (bits & 0x0020) != 0;
            look.last_row = (bits & 0x0040) != 0;
            look.first_col = (bits & 0x0080) != 0;
            look.last_col = (bits & 0x0100) != 0;
            look.h_band = (bits & 0x0200) == 0;
            look.v_band = (bits & 0x0400) == 0;
        }
        if let Some(v) = el.attr(W_NS, "firstRow") {
            look.first_row = on_off_value(Some(v));
        }
        if let Some(v) = el.attr(W_NS, "lastRow") {
            look.last_row = on_off_value(Some(v));
        }
        if let Some(v) = el.attr(W_NS, "firstColumn") {
            look.first_col = on_off_value(Some(v));
        }
        if let Some(v) = el.attr(W_NS, "lastColumn") {
            look.last_col = on_off_value(Some(v));
        }
        if let Some(v) = el.attr(W_NS, "noHBand") {
            look.h_band = !on_off_value(Some(v));
        }
        if let Some(v) = el.attr(W_NS, "noVBand") {
            look.v_band = !on_off_value(Some(v));
        }
        look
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
    fn apply_child(&mut self, el: &StartElement) {
        if el.name.namespace.as_deref() != Some(W_NS) {
            return;
        }
        let val = on_off_value(el.attr(W_NS, "val"));
        match el.name.local.as_str() {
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

#[derive(Clone, Copy, Debug, Default)]
struct TableRowStylePatch {
    is_header: Option<bool>,
    cant_split: Option<bool>,
    row_height: Option<RowHeight>,
}

impl TableRowStylePatch {
    fn is_empty(&self) -> bool {
        self.is_header.is_none() && self.cant_split.is_none() && self.row_height.is_none()
    }

    fn merge(&mut self, source: Self) {
        if source.is_header.is_some() {
            self.is_header = source.is_header;
        }
        if source.cant_split.is_some() {
            self.cant_split = source.cant_split;
        }
        if source.row_height.is_some() {
            self.row_height = source.row_height;
        }
    }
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
    tr_patch: TableRowStylePatch,
    tbl_style_prs: BTreeMap<String, CellFormatPatch>,
    tbl_style_tr_prs: BTreeMap<String, TableRowStylePatch>,
}

#[derive(Clone, Debug)]
struct ResolvedStyle {
    name: Option<String>,
    based_on: Option<String>,
    paragraph_format: ParagraphFormat,
    layout_flags: StyleLayoutFlags,
    run_format: RunFormat,
    heading_level: Option<u8>,
    own_numbering: Option<NumberingProperties>,
    cell_format_chain: Vec<CellFormatPatch>,
    tr_patch: TableRowStylePatch,
    tbl_style_prs: BTreeMap<String, CellFormatPatch>,
    tbl_style_tr_prs: BTreeMap<String, TableRowStylePatch>,
}

#[derive(Default)]
struct ResolvedStyles {
    map: HashMap<String, Arc<ResolvedStyle>>,
    order: Vec<String>,
}

impl ResolvedStyles {
    fn get(&self, style_id: &str) -> Option<&ResolvedStyle> {
        self.map.get(style_id).map(Arc::as_ref)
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
    restart_level: Option<u8>,
    p_style: Option<String>,
    is_lgl: bool,
    format_properties: RunFormat,
    paragraph_format: ParagraphFormat,
}

#[derive(Clone, Debug, Default)]
struct NumberingDefinitions {
    numbers: BTreeMap<String, String>,
    levels: BTreeMap<(String, u8), Arc<NumberingLevel>>,
    style_links: BTreeMap<String, (String, u8)>,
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
    document_path: &'a str,
    doc_dir: &'a str,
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
    bookmarks: Vec<Bookmark>,
    pending_bookmarks: Vec<(String, String)>,
    tracked_records: Vec<TrackedChangeRecord>,
    warnings: &'a mut Vec<Diagnostic>,
}

struct TableDrawingContext<'a> {
    document_path: &'a str,
    doc_dir: &'a str,
    rels: &'a BTreeMap<String, (String, String)>,
    media_policy: MediaPolicy,
    media_paths: &'a BTreeSet<String>,
    binary_part_digests: &'a BTreeMap<String, String>,
    binary_part_formats: &'a BTreeMap<String, String>,
}

struct TableBodyOut<'a> {
    bookmarks: &'a mut Vec<Bookmark>,
    revisions: &'a mut Vec<TrackedChangeRecord>,
    resources: &'a mut Vec<Resource>,
    figure_index: &'a mut u32,
    footnote_anchors: &'a mut BTreeMap<String, String>,
    endnote_anchors: &'a mut BTreeMap<String, String>,
    comment_anchors: &'a mut BTreeMap<String, String>,
}

struct TableContext<'a> {
    styles: &'a ResolvedStyles,
    defaults: &'a ParagraphDefaults,
    numbering: &'a NumberingDefinitions,
    theme: &'a Theme,
    drawing_ctx: Option<TableDrawingContext<'a>>,
}

struct HeaderFieldState {
    fields: Vec<OpenField>,
    cached_fields: BTreeSet<String>,
    paragraph_texts: Vec<String>,
    floating_figures: Vec<Block>,
    figure_index: u32,
    watermarks: Vec<HeaderWatermark>,
}

struct HeaderFooterStore<'a> {
    archive: &'a mut DocxArchive,
    hf_parts: &'a BTreeSet<String>,
    part_rels: &'a BTreeMap<String, BTreeMap<String, (String, String)>>,
    media_policy: MediaPolicy,
    media_paths: &'a BTreeSet<String>,
    binary_part_digests: &'a BTreeMap<String, String>,
    binary_part_formats: &'a BTreeMap<String, String>,
    cache: BTreeMap<String, Arc<ParsedHeaderFooter>>,
    deferred_warnings: Vec<Diagnostic>,
    extra_resources: Vec<Resource>,
    extra_links: Vec<Hyperlink>,
    source: &'a DocumentSource,
    styles: &'a ResolvedStyles,
    defaults: &'a ParagraphDefaults,
    theme: &'a Theme,
}

impl<'a> HeaderFooterStore<'a> {
    fn resolve(
        &mut self,
        part_name: &str,
    ) -> Result<Option<Arc<ParsedHeaderFooter>>, DocsightError> {
        if let Some(existing) = self.cache.get(part_name) {
            return Ok(Some(Arc::clone(existing)));
        }
        if !self.hf_parts.contains(part_name) {
            return Ok(None);
        }
        let part_path = format!("/{part_name}");
        let owner_dir = part_dir(part_name);
        let empty_rels = BTreeMap::new();
        let rels = self.part_rels.get(part_name).unwrap_or(&empty_rels);
        let mut warnings = Vec::new();
        let styles = self.styles;
        let defaults = self.defaults;
        let theme = self.theme;
        let source = self.source;
        let media_policy = self.media_policy;
        let media_paths = self.media_paths;
        let binary_part_digests = self.binary_part_digests;
        let binary_part_formats = self.binary_part_formats;
        let extra_resources = &mut self.extra_resources;
        let extra_links = &mut self.extra_links;
        let Some(parsed_raw) = self.archive.with_xml_reader(part_name, |reader| {
            parse_header_footer_once(
                reader,
                &part_path,
                owner_dir,
                rels,
                source,
                styles,
                defaults,
                theme,
                media_policy,
                media_paths,
                binary_part_digests,
                binary_part_formats,
                extra_resources,
                extra_links,
                &mut warnings,
            )
        })?
        else {
            return Ok(None);
        };
        let parsed = Arc::new(parsed_raw);
        self.deferred_warnings.extend(warnings);
        self.cache.insert(part_name.to_owned(), Arc::clone(&parsed));
        Ok(Some(parsed))
    }
}

pub fn parse_docx(source: &DocumentSource) -> Result<Document, DocsightError> {
    parse_docx_with_media_policy(source, MediaPolicy::HashAndLoad)
}

pub fn parse_docx_with_budget(
    source: &DocumentSource,
    budget: &docsight_core::ResourceBudget,
) -> Result<Document, DocsightError> {
    parse_docx_with_media_policy_and_budget(source, MediaPolicy::HashAndLoad, budget)
}

pub fn parse_docx_with_media_policy(
    source: &DocumentSource,
    media_policy: MediaPolicy,
) -> Result<Document, DocsightError> {
    parse_docx_with_media_policy_and_budget(
        source,
        media_policy,
        &docsight_core::ResourceBudget::default(),
    )
}

pub fn parse_docx_with_media_policy_and_budget(
    source: &DocumentSource,
    media_policy: MediaPolicy,
    budget: &docsight_core::ResourceBudget,
) -> Result<Document, DocsightError> {
    budget.validate()?;
    if source.format() != DocumentFormat::Docx {
        return Err(DocsightError::UnsupportedOperation {
            operation: "DOCX structural parsing".to_owned(),
            format: source.format(),
        });
    }
    let mut archive = DocxArchive::open_from_source(Arc::clone(source.source()), budget)?;
    parse_docx_from_archive(source, &mut archive, media_policy)
}

pub fn parse_docx_from_archive(
    source: &DocumentSource,
    archive: &mut DocxArchive,
    media_policy: MediaPolicy,
) -> Result<Document, DocsightError> {
    if source.format() != DocumentFormat::Docx {
        return Err(DocsightError::UnsupportedOperation {
            operation: "DOCX structural parsing".to_owned(),
            format: source.format(),
        });
    }
    let manifest = archive.read_manifest(media_policy)?;
    let doc_dir = part_dir(&manifest.document_path);
    let doc_prefix = format!("/{}", manifest.document_path);
    let rels = &manifest.doc_rels;
    let part_rels_map = &manifest.part_rels;
    let even_and_odd = match manifest.settings_path.as_deref() {
        Some(path) => match archive.open_xml_part(path)? {
            Some(mut part) => {
                let result = even_and_odd_headers(part.reader());
                part.finish_with(result)?
            }
            None => false,
        },
        None => false,
    };
    let theme = match manifest.theme_path.as_deref() {
        Some(path) => match archive.open_xml_part(path)? {
            Some(mut part) => {
                let result = parse_theme(part.reader());
                part.finish_with(result)?
            }
            None => Theme::default(),
        },
        None => Theme::default(),
    };
    let font_table = match manifest.font_table_path.as_deref() {
        Some(path) => match archive.open_xml_part(path)? {
            Some(mut part) => {
                let result = parse_font_table(part.reader());
                part.finish_with(result)?
            }
            None => Vec::new(),
        },
        None => Vec::new(),
    };
    let custom_xml_parts: Vec<CustomXmlPart> = manifest
        .custom_xml_digests
        .iter()
        .map(|(path, sha256)| CustomXmlPart {
            path: path.clone(),
            sha256: sha256.clone(),
        })
        .collect();
    let mut rounded_measures = 0_usize;
    let (styles, paragraph_defaults) = match manifest.styles_path.as_deref() {
        Some(path) => archive
            .with_xml_reader(path, |reader| {
                parse_styles_and_defaults(reader, &theme, &mut rounded_measures)
            })?
            .unwrap_or_default(),
        None => (ResolvedStyles::default(), ParagraphDefaults::default()),
    };
    let numbering = match manifest.numbering_path.as_deref() {
        Some(path) => archive
            .with_xml_reader(path, |reader| parse_numbering(reader, &theme))?
            .unwrap_or_default(),
        None => NumberingDefinitions::default(),
    };

    let mut hf_parts: BTreeSet<String> = manifest.header_paths.clone();
    hf_parts.extend(manifest.footer_paths.iter().cloned());

    let mut blocks = Vec::new();
    let mut sections = Vec::new();
    let mut warnings = Vec::new();
    let mut resources = Vec::new();
    let mut links = Vec::new();
    preserve_inert_parts(
        source,
        &manifest.inert_part_digests,
        &mut resources,
        &mut warnings,
    )?;

    let mut body_ctx = BodyContext {
        source,
        document_path: &manifest.document_path,
        doc_dir,
        rels,
        media_policy,
        media_paths: &manifest.media_paths,
        binary_part_digests: &manifest.binary_part_digests,
        binary_part_formats: &manifest.binary_part_formats,
        resources: &mut resources,
        links: &mut links,
        link_counter: 0,
        figure_index: 0,
        footnote_anchors: BTreeMap::new(),
        endnote_anchors: BTreeMap::new(),
        comment_anchors: BTreeMap::new(),
        bookmarks: Vec::new(),
        pending_bookmarks: Vec::new(),
        tracked_records: Vec::new(),
        warnings: &mut warnings,
    };

    let mut pending_sections: Vec<(SectionSpec, String, Option<ObjectId>)> = Vec::new();
    let mut body_open = false;
    let mut sdt_stack: Vec<usize> = Vec::new();
    let mut custom_xml_stack: Vec<usize> = Vec::new();
    let mut body_rev_depth = 0_usize;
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
        theme: &theme,
        drawing_ctx: Some(TableDrawingContext {
            document_path: &manifest.document_path,
            doc_dir,
            rels,
            media_policy,
            media_paths: &manifest.media_paths,
            binary_part_digests: &manifest.binary_part_digests,
            binary_part_formats: &manifest.binary_part_formats,
        }),
    };

    let found_body = archive
        .with_xml_reader(&manifest.document_path, |reader| {
            let mut found_body = false;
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
                    XmlEvent::End { name, .. } => {
                        if name.has_name(W_NS, "customXml") && !custom_xml_stack.is_empty() {
                            custom_xml_stack.pop();
                        } else if (name.has_name(W_NS, "ins")
                            || name.has_name(W_NS, "del")
                            || name.has_name(W_NS, "moveFrom")
                            || name.has_name(W_NS, "moveTo"))
                            && body_rev_depth > 0
                        {
                            body_rev_depth -= 1;
                        } else if let Some(depth) = sdt_stack.last_mut() {
                            if *depth == 0 {
                                sdt_stack.pop();
                            } else {
                                *depth -= 1;
                            }
                        } else {
                            body_open = false;
                        }
                        continue;
                    }
                    XmlEvent::Text(_) => continue,
                    XmlEvent::Eof => break,
                };
                rounded_measures += count_element_rounded_measures(&el);
                count_tracked_change(&el, &mut insertions, &mut deletions);
                record_outside_tracked_change(&el, &mut body_ctx.tracked_records);

                if tracked_change_kind(&el).is_some() {
                    if !is_empty {
                        body_rev_depth += 1;
                    }
                    continue;
                }
                if el.has_name(W_NS, "customXml") {
                    if !is_empty {
                        custom_xml_stack.push(0);
                    }
                    continue;
                }
                if el.has_name(W_NS, "customXmlPr") && !custom_xml_stack.is_empty() {
                    if !is_empty {
                        skip_element(reader)?;
                    }
                    continue;
                }
                if el.has_name(W_NS, "sdt") {
                    if !is_empty {
                        sdt_stack.push(0);
                    }
                    continue;
                }
                if el.has_name(W_NS, "sdtContent") && !sdt_stack.is_empty() {
                    if !is_empty && let Some(depth) = sdt_stack.last_mut() {
                        *depth += 1;
                    }
                    continue;
                }
                if (el.has_name(W_NS, "sdtPr") || el.has_name(W_NS, "sdtEndPr"))
                    && !sdt_stack.is_empty()
                {
                    if !is_empty {
                        skip_element(reader)?;
                    }
                    continue;
                }
                if el.has_name(W_NS, "bookmarkStart") {
                    if let (Some(id), Some(name)) = (
                        el.attr_ns_or_local(W_NS, "id"),
                        el.attr_ns_or_local(W_NS, "name"),
                    ) {
                        body_ctx
                            .pending_bookmarks
                            .push((id.to_owned(), name.to_owned()));
                    }
                    if !is_empty {
                        skip_element(reader)?;
                    }
                    continue;
                }
                if el.has_name(W_NS, "bookmarkEnd") {
                    if !is_empty {
                        skip_element(reader)?;
                    }
                    continue;
                }

                if el.has_name(W_NS, "p") {
                    paragraph_index = paragraph_index
                        .checked_add(1)
                        .ok_or_else(block_count_error)?;
                    let paragraph_path = format!("{doc_prefix}::body/p[{paragraph_index}]");
                    let streamed = stream_paragraph(
                        reader,
                        is_empty,
                        &paragraph_path,
                        source,
                        &styles,
                        &paragraph_defaults,
                        &numbering,
                        &theme,
                        &mut reading_order,
                        Some(&mut body_ctx),
                        &mut rounded_measures,
                        &mut insertions,
                        &mut deletions,
                    )?;
                    body_ctx.warnings.extend(streamed.warnings);
                    if let Some(first_block) = streamed.blocks.first() {
                        for (bm_id, bm_name) in body_ctx.pending_bookmarks.drain(..) {
                            body_ctx.bookmarks.push(Bookmark {
                                id: bm_id,
                                name: bm_name,
                                block_id: Some(first_block.id),
                                page: None,
                            });
                        }
                    }
                    blocks.extend(streamed.blocks);
                    if let Some(spec) = streamed.section_spec {
                        let source_path = format!("{paragraph_path}/pPr/sectPr");
                        let last_block_id = section_last_block(&blocks, section_start_block);
                        pending_sections.push((spec, source_path, last_block_id));
                        section_start_block = blocks.len();
                    }
                } else if el.has_name(W_NS, "tbl") {
                    table_index = table_index.checked_add(1).ok_or_else(block_count_error)?;
                    reading_order = reading_order.checked_add(1).ok_or_else(block_count_error)?;
                    let source_path = format!("{doc_prefix}::body/tbl[{table_index}]");
                    let mut table_out = TableBodyOut {
                        bookmarks: &mut body_ctx.bookmarks,
                        revisions: &mut body_ctx.tracked_records,
                        resources: body_ctx.resources,
                        figure_index: &mut body_ctx.figure_index,
                        footnote_anchors: &mut body_ctx.footnote_anchors,
                        endnote_anchors: &mut body_ctx.endnote_anchors,
                        comment_anchors: &mut body_ctx.comment_anchors,
                    };
                    let (id, table_block, span) = stream_table_at(
                        reader,
                        is_empty,
                        source_path,
                        source,
                        0,
                        &table_ctx,
                        None,
                        Some(&mut table_out),
                        body_ctx.warnings,
                        &mut rounded_measures,
                        &mut insertions,
                        &mut deletions,
                    )?;
                    for (bm_id, bm_name) in body_ctx.pending_bookmarks.drain(..) {
                        body_ctx.bookmarks.push(Bookmark {
                            id: bm_id,
                            name: bm_name,
                            block_id: Some(id),
                            page: None,
                        });
                    }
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
                        stream_section_spec(reader, &mut rounded_measures)?
                    };
                    let source_path = format!("{doc_prefix}::body/sectPr[{body_section_index}]");
                    let last_block_id = section_last_block(&blocks, section_start_block);
                    pending_sections.push((spec, source_path, last_block_id));
                    section_start_block = blocks.len();
                } else {
                    unknown_index = unknown_index.checked_add(1).ok_or_else(block_count_error)?;
                    reading_order = reading_order.checked_add(1).ok_or_else(block_count_error)?;
                    let raw_tag = el.name.local.clone();
                    let child_names = if is_empty {
                        BTreeSet::new()
                    } else {
                        stream_unknown_children(
                            reader,
                            &mut rounded_measures,
                            &mut insertions,
                            &mut deletions,
                            Some(&mut body_ctx.tracked_records),
                        )?
                    };
                    blocks.push(build_unknown_body_element(
                        raw_tag,
                        child_names,
                        unknown_index,
                        source,
                        &doc_prefix,
                        reading_order,
                        body_ctx.warnings,
                    )?);
                }
            }
            Ok(found_body)
        })?
        .ok_or_else(|| DocsightError::MalformedDocument {
            message: format!("required OOXML part is missing: {}", manifest.document_path),
        })?;

    if !found_body {
        return Err(DocsightError::MalformedDocument {
            message: format!("{} has no w:body", manifest.document_path),
        });
    }

    let footnote_anchors = std::mem::take(&mut body_ctx.footnote_anchors);
    let endnote_anchors = std::mem::take(&mut body_ctx.endnote_anchors);
    let comment_anchors = std::mem::take(&mut body_ctx.comment_anchors);
    let mut bookmarks = std::mem::take(&mut body_ctx.bookmarks);
    for (bm_id, bm_name) in body_ctx.pending_bookmarks.drain(..) {
        bookmarks.push(Bookmark {
            id: bm_id,
            name: bm_name,
            block_id: None,
            page: None,
        });
    }
    let tracked_records = std::mem::take(&mut body_ctx.tracked_records);

    let mut hf_store = HeaderFooterStore {
        archive,
        hf_parts: &hf_parts,
        part_rels: part_rels_map,
        media_policy,
        media_paths: &manifest.media_paths,
        binary_part_digests: &manifest.binary_part_digests,
        binary_part_formats: &manifest.binary_part_formats,
        cache: BTreeMap::new(),
        deferred_warnings: Vec::new(),
        extra_resources: Vec::new(),
        extra_links: Vec::new(),
        source,
        styles: &styles,
        defaults: &paragraph_defaults,
        theme: &theme,
    };
    for (spec, source_path, last_block_id) in pending_sections {
        let location = SectionLocation {
            index: next_section_index(&sections)?,
            source_path: &source_path,
            last_block_id,
        };
        let section = build_section(
            spec,
            location,
            sections.last(),
            source,
            doc_dir,
            rels,
            even_and_odd,
            &mut |part_name| hf_store.resolve(part_name),
            &mut warnings,
        )?;
        sections.push(section);
    }

    let mut extra_resources = std::mem::take(&mut hf_store.extra_resources);
    let mut extra_links = std::mem::take(&mut hf_store.extra_links);
    let mut hf_warnings = std::mem::take(&mut hf_store.deferred_warnings);
    drop(hf_store);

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
            "{doc_prefix}::body/sectPr[{}]",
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
        )?);
    }

    for resource in extra_resources.drain(..) {
        if !resources.iter().any(|existing| existing.id == resource.id) {
            resources.push(resource);
        }
    }
    links.append(&mut extra_links);

    let empty_rels = BTreeMap::new();
    let fn_path = manifest
        .footnotes_path
        .as_deref()
        .unwrap_or("word/footnotes.xml");
    let fn_rels = part_rels_map.get(fn_path).unwrap_or(&empty_rels);
    if let Some(fn_blocks) = archive.with_xml_reader(fn_path, |reader| {
        parse_notes(
            reader,
            fn_path,
            part_dir(fn_path),
            fn_rels,
            source,
            "footnote",
            NoteKind::Footnote,
            &mut reading_order,
            &footnote_anchors,
            media_policy,
            &manifest.media_paths,
            &manifest.binary_part_digests,
            &manifest.binary_part_formats,
            &mut resources,
            &mut links,
            &mut warnings,
        )
    })? {
        blocks.extend(fn_blocks);
    }

    let en_path = manifest
        .endnotes_path
        .as_deref()
        .unwrap_or("word/endnotes.xml");
    let en_rels = part_rels_map.get(en_path).unwrap_or(&empty_rels);
    if let Some(en_blocks) = archive.with_xml_reader(en_path, |reader| {
        parse_notes(
            reader,
            en_path,
            part_dir(en_path),
            en_rels,
            source,
            "endnote",
            NoteKind::Endnote,
            &mut reading_order,
            &endnote_anchors,
            media_policy,
            &manifest.media_paths,
            &manifest.binary_part_digests,
            &manifest.binary_part_formats,
            &mut resources,
            &mut links,
            &mut warnings,
        )
    })? {
        blocks.extend(en_blocks);
    }

    let cmt_path = manifest
        .comments_path
        .as_deref()
        .unwrap_or("word/comments.xml");
    let cmt_rels = part_rels_map.get(cmt_path).unwrap_or(&empty_rels);
    let comments = archive
        .with_xml_reader(cmt_path, |reader| {
            parse_comments(
                reader,
                cmt_path,
                part_dir(cmt_path),
                cmt_rels,
                source,
                &comment_anchors,
                media_policy,
                &manifest.media_paths,
                &manifest.binary_part_digests,
                &manifest.binary_part_formats,
                &mut resources,
                &mut links,
                &mut warnings,
            )
        })?
        .unwrap_or_default();
    let tracked_changes = TrackedChanges {
        insertions,
        deletions,
        records: tracked_records,
    };

    warnings.append(&mut hf_warnings);
    realize_numbering(&mut blocks, &numbering, &mut BTreeMap::new())?;
    let converted_styles = styles.exported();

    let mut metadata = DocumentMetadata::default();
    if let Some(core_path) = manifest.core_path.as_deref() {
        let _ = archive.with_xml_reader(core_path, |reader| {
            parse_core_metadata(reader, &mut metadata)
        })?;
    }
    if let Some(ext_path) = manifest.extended_path.as_deref() {
        let _ = archive.with_xml_reader(ext_path, |reader| {
            parse_extended_metadata(reader, &mut metadata)
        })?;
    }
    if let Some(custom_path) = manifest.custom_path.as_deref()
        && let Some(mut part) = archive.open_xml_part(custom_path)?
    {
        let result = parse_custom_properties(part.reader());
        metadata.custom_properties = part.finish_with(result)?;
    }

    let document = Document {
        version: IrVersion::current(),
        id: source.id(),
        sha256: source.sha256().to_owned(),
        format: DocumentFormat::Docx,
        size_bytes: source.size_bytes(),
        metadata,
        styles: converted_styles,
        sections,
        pages: Vec::new(),
        blocks,
        resources,
        links,
        comments,
        tracked_changes,
        warnings,
        outlines: Vec::new(),
        page_labels: Vec::new(),
        structure_tree: Vec::new(),
        form_fields: Vec::new(),
        xmp_metadata: None,
        attachments: Vec::new(),
        bookmarks,
        font_table,
        custom_xml_parts,
    };
    validate_canonical(&document)?;
    Ok(document)
}

fn record_outside_tracked_change(el: &StartElement, records: &mut Vec<TrackedChangeRecord>) {
    if let Some(kind) = tracked_change_kind(el) {
        records.push(TrackedChangeRecord {
            id: el.attr_ns_or_local(W_NS, "id").unwrap_or("").to_owned(),
            kind,
            author: el.attr_ns_or_local(W_NS, "author").map(str::to_owned),
            date: el.attr_ns_or_local(W_NS, "date").map(str::to_owned),
            text: String::new(),
            block_id: None,
        });
    }
}

fn count_tracked_change(el: &StartElement, insertions: &mut usize, deletions: &mut usize) {
    if el.name.namespace.as_deref() == Some(W_NS) {
        if el.name.local == "ins" || el.name.local == "moveTo" {
            *insertions += 1;
        } else if el.name.local == "del" || el.name.local == "moveFrom" {
            *deletions += 1;
        }
    }
}

fn skip_element<R: BufRead>(reader: &mut XmlReader<R>) -> Result<(), DocsightError> {
    let mut depth = 1_usize;
    loop {
        match reader.next_event()? {
            XmlEvent::Start(_) => depth += 1,
            XmlEvent::End { .. } => {
                depth -= 1;
                if depth == 0 {
                    return Ok(());
                }
            }
            XmlEvent::Empty(_) | XmlEvent::Text(_) => {}
            XmlEvent::Eof => {
                return Err(DocsightError::MalformedDocument {
                    message: "invalid OOXML: unclosed element".to_owned(),
                });
            }
        }
    }
}

fn stream_unknown_children<R: BufRead>(
    reader: &mut XmlReader<R>,
    rounded_measures: &mut usize,
    insertions: &mut usize,
    deletions: &mut usize,
    mut tracked_records: Option<&mut Vec<TrackedChangeRecord>>,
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
        if let Some(records) = tracked_records.as_deref_mut() {
            record_outside_tracked_change(&el, records);
        }
        if depth == 1 {
            child_names.insert(el.name.local);
        }
        if !is_empty {
            depth += 1;
        }
    }
}

fn parse_core_metadata<R: BufRead>(
    reader: &mut XmlReader<R>,
    metadata: &mut DocumentMetadata,
) -> Result<(), DocsightError> {
    let mut depth = 0_usize;
    let mut active: Option<&'static str> = None;
    let mut text = String::new();
    loop {
        match reader.next_event()? {
            XmlEvent::Start(el) => {
                depth += 1;
                if depth == 2 && el.name.namespace.as_deref() == Some(DC_NS) {
                    active = match el.name.local.as_str() {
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
            XmlEvent::Eof => return Ok(()),
        }
    }
}

fn parse_extended_metadata<R: BufRead>(
    reader: &mut XmlReader<R>,
    metadata: &mut DocumentMetadata,
) -> Result<(), DocsightError> {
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
            XmlEvent::Eof => return Ok(()),
        }
    }
}

fn preserve_inert_parts(
    source: &DocumentSource,
    inert_part_digests: &BTreeMap<String, String>,
    resources: &mut Vec<Resource>,
    warnings: &mut Vec<Diagnostic>,
) -> Result<(), DocsightError> {
    for (path, digest) in inert_part_digests {
        let id = source.object_id("res", path)?;
        let lower = path.to_ascii_lowercase();
        let code = if lower.starts_with("word/embeddings/") {
            "DOCX_EMBEDDED_OBJECT_INERT"
        } else {
            "DOCX_ACTIVE_CONTENT_INERT"
        };
        resources.push(Resource {
            id,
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
        .map(|block| block.id)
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

pub(crate) fn parse_relationships_reader<R: BufRead>(
    reader: &mut XmlReader<R>,
    source_dir: &str,
) -> Result<BTreeMap<String, (String, String)>, DocsightError> {
    let mut map = BTreeMap::new();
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
            None if !looks_external && normalize_internal_target(source_dir, target).is_some() => {}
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
    is_wsp: bool,
    has_cust_geom: bool,
    has_txbx: bool,
    has_rotation: bool,
    has_unsupported_effect: bool,
    width: Option<String>,
    height: Option<String>,
    fill_argb: Option<u32>,
    no_fill: bool,
    stroke_argb: Option<u32>,
    stroke_width_pt: Option<f32>,
    stroke_no_fill: bool,
    has_ln: bool,
    round_adj_ratio: Option<f32>,
    is_anchor: bool,
    horizontal_from: Option<String>,
    vertical_from: Option<String>,
    offset_x_raw: Option<String>,
    offset_y_raw: Option<String>,
    wrap: Option<FloatingWrap>,
    textbox_blocks: Vec<Block>,
    textbox_warnings: Vec<Diagnostic>,
}

impl DrawingFacts {
    #[allow(clippy::too_many_arguments)]
    fn observe(
        &mut self,
        el: &StartElement,
        in_sp_pr: bool,
        in_ln: bool,
        in_solid_fill: bool,
        in_av_lst: bool,
        in_effect_lst: bool,
        in_color: bool,
        theme: &Theme,
    ) -> Result<(), DocsightError> {
        if in_effect_lst {
            self.has_unsupported_effect = true;
            return Ok(());
        }
        if in_color {
            if el.name.local == "alpha" {
                if let Some(raw) = el.attr_local("val")
                    && let Ok(val) = raw.trim().parse::<u32>()
                    && val <= 100_000
                {
                    let alpha = ((u64::from(val) * 255 + 50_000) / 100_000) as u32;
                    let slot = if in_ln {
                        &mut self.stroke_argb
                    } else {
                        &mut self.fill_argb
                    };
                    if let Some(argb) = slot.as_mut() {
                        *argb = (*argb & 0x00FF_FFFF) | (alpha << 24);
                    } else {
                        self.has_unsupported_effect = true;
                    }
                } else {
                    self.has_unsupported_effect = true;
                }
            } else {
                self.has_unsupported_effect = true;
            }
            return Ok(());
        }
        match el.name.local.as_str() {
            "anchor" => {
                self.is_anchor = true;
            }
            "wsp" if el.name.namespace.as_deref() == Some(WPS_NS) => {
                self.is_wsp = true;
            }
            "txbx" if el.name.namespace.as_deref() == Some(WPS_NS) => {
                self.has_txbx = true;
            }
            "custGeom" if el.name.namespace.as_deref() == Some(A_NS) => {
                self.has_cust_geom = true;
            }
            "xfrm" if in_sp_pr => {
                if let Some(rot) = el.attr_local("rot") {
                    let non_zero = rot
                        .trim()
                        .parse::<i64>()
                        .map(|v| v % 21_600_000 != 0)
                        .unwrap_or(true);
                    if non_zero {
                        self.has_rotation = true;
                    }
                }
                if matches!(
                    el.attr_local("flipH").map(str::trim),
                    Some("1") | Some("true") | Some("TRUE")
                ) || matches!(
                    el.attr_local("flipV").map(str::trim),
                    Some("1") | Some("true") | Some("TRUE")
                ) {
                    self.has_rotation = true;
                }
            }
            "effectDag" | "gradFill" | "pattFill" | "blipFill" if in_sp_pr && !in_ln => {
                self.has_unsupported_effect = true;
            }
            "positionH" => {
                self.horizontal_from = el.attr_local("relativeFrom").map(str::to_owned);
            }
            "positionV" => {
                self.vertical_from = el.attr_local("relativeFrom").map(str::to_owned);
            }
            "wrapNone" => self.wrap = Some(FloatingWrap::None),
            "wrapSquare" => self.wrap = Some(FloatingWrap::Square),
            "wrapTight" => self.wrap = Some(FloatingWrap::Tight),
            "wrapThrough" => self.wrap = Some(FloatingWrap::Through),
            "wrapTopAndBottom" => self.wrap = Some(FloatingWrap::TopAndBottom),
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
            "gd" if in_av_lst && self.round_adj_ratio.is_none() => {
                if el.attr_local("name") == Some("adj")
                    && let Some(fmla) = el.attr_local("fmla")
                    && let Some(raw) = fmla.trim().strip_prefix("val ")
                    && let Ok(val) = raw.trim().parse::<f32>()
                    && val.is_finite()
                {
                    self.round_adj_ratio = Some((val / 100_000.0).clamp(0.0, 0.5));
                }
            }
            "extent" if self.width.is_none() && self.height.is_none() => {
                self.width = el.attr_local("cx").map(str::to_owned);
                self.height = el.attr_local("cy").map(str::to_owned);
            }
            "ext" if in_sp_pr && self.width.is_none() && self.height.is_none() => {
                self.width = el.attr_local("cx").map(str::to_owned);
                self.height = el.attr_local("cy").map(str::to_owned);
            }
            "ln" if in_sp_pr => {
                self.has_ln = true;
                if let Some(w) = el.attr_local("w") {
                    let pt = emu_non_negative_to_points(w, "shape stroke width")?;
                    self.stroke_width_pt = Some(pt);
                }
            }
            "noFill" if in_sp_pr => {
                if in_ln {
                    self.stroke_no_fill = true;
                    self.stroke_argb = None;
                } else {
                    self.no_fill = true;
                    self.fill_argb = None;
                }
            }
            "srgbClr" if in_sp_pr && in_solid_fill => {
                if let Some(val) = el.attr_local("val") {
                    let argb = parse_argb(val)?;
                    if in_ln {
                        self.stroke_argb = Some(argb);
                    } else {
                        self.fill_argb = Some(argb);
                    }
                }
            }
            "schemeClr" if in_sp_pr && in_solid_fill => {
                if let Some(slot) = el.attr_local("val")
                    && let Some(argb) = theme.resolve_color(slot, None, None)
                {
                    if in_ln {
                        self.stroke_argb = Some(argb);
                    } else {
                        self.fill_argb = Some(argb);
                    }
                } else {
                    self.has_unsupported_effect = true;
                }
            }
            "sysClr" | "scrgbClr" | "hslClr" | "prstClr" if in_sp_pr && in_solid_fill => {
                self.has_unsupported_effect = true;
            }
            _ => {}
        }
        Ok(())
    }

    fn observe_header_figure(&mut self, el: &StartElement) {
        match el.name.local.as_str() {
            "anchor" => {
                self.is_anchor = true;
            }
            "positionH" => {
                self.horizontal_from = el.attr_local("relativeFrom").map(str::to_owned);
            }
            "positionV" => {
                self.vertical_from = el.attr_local("relativeFrom").map(str::to_owned);
            }
            "wrapNone" => self.wrap = Some(FloatingWrap::None),
            "wrapSquare" => self.wrap = Some(FloatingWrap::Square),
            "wrapTight" => self.wrap = Some(FloatingWrap::Tight),
            "wrapThrough" => self.wrap = Some(FloatingWrap::Through),
            "wrapTopAndBottom" => self.wrap = Some(FloatingWrap::TopAndBottom),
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
            "extent" if self.width.is_none() && self.height.is_none() => {
                self.width = el.attr_local("cx").map(str::to_owned);
                self.height = el.attr_local("cy").map(str::to_owned);
            }
            _ => {}
        }
    }

    fn is_shape(&self) -> bool {
        self.embed.is_none()
            && (self.is_wsp || self.shape_type.is_some() || self.has_cust_geom || self.has_txbx)
    }

    fn floating_anchor(&self) -> Result<Option<FloatingAnchor>, DocsightError> {
        if !self.is_anchor {
            return Ok(None);
        }
        let offset_x_pt = match self.offset_x_raw.as_deref() {
            Some(raw) => emu_signed_to_points(raw.trim(), "floating horizontal offset")?,
            None => 0.0,
        };
        let offset_y_pt = match self.offset_y_raw.as_deref() {
            Some(raw) => emu_signed_to_points(raw.trim(), "floating vertical offset")?,
            None => 0.0,
        };
        Ok(Some(FloatingAnchor {
            offset_x_pt,
            offset_y_pt,
            wrap: self.wrap.unwrap_or(FloatingWrap::None),
            horizontal_from: self.horizontal_from.clone(),
            vertical_from: self.vertical_from.clone(),
        }))
    }
}

fn rewrite_shape_textbox_blocks(
    blocks: &mut [Block],
    shape_id: ObjectId,
    shape_path: &str,
    source: &DocumentSource,
    warnings: &mut [Diagnostic],
) -> Result<(), DocsightError> {
    let mut id_map = BTreeMap::new();
    for (index, block) in blocks.iter_mut().enumerate() {
        let original = block.id;
        let prefix = match block.kind {
            BlockKind::Heading => "h",
            BlockKind::ListItem => "li",
            BlockKind::Table => "tbl",
            BlockKind::Figure => "fig",
            BlockKind::Shape => "shape",
            BlockKind::Note => "note",
            BlockKind::Unknown => "unk",
            BlockKind::Paragraph => "p",
        };
        let new_path = format!("{shape_path}/txbx/{prefix}[{}]", index + 1);
        let new_id = source.object_id(prefix, &new_path)?;
        block.id = new_id;
        block.source = SourceSpan::new(new_path.clone());
        for run in &mut block.inline_runs {
            run.source = SourceSpan::new(new_path.clone());
        }
        id_map.insert(original, new_id);
    }
    for warning in warnings {
        match warning.object {
            Some(object) => {
                if let Some(mapped) = id_map.get(&object).copied() {
                    warning.object = Some(mapped);
                }
            }
            None => {
                warning.object = Some(shape_id);
            }
        }
    }
    Ok(())
}

fn finalize_figures(
    drawings: Vec<DrawingFacts>,
    body_ctx: &mut BodyContext<'_>,
    reading_order: &mut u32,
) -> Result<Vec<Block>, DocsightError> {
    let mut figures = Vec::with_capacity(drawings.len());
    let doc_prefix = format!("/{}", body_ctx.document_path);
    for mut facts in drawings {
        body_ctx.figure_index = body_ctx
            .figure_index
            .checked_add(1)
            .ok_or_else(block_count_error)?;
        *reading_order = reading_order.checked_add(1).ok_or_else(block_count_error)?;
        let figure_index = body_ctx.figure_index;
        let mut width_pt = None;
        let mut height_pt = None;
        let floating = facts.floating_anchor()?;
        let alt_text = facts.alt_text.clone();
        let mut resource_id = None;

        if facts.is_shape() {
            let source_path = format!("{doc_prefix}::shape[{figure_index}]");
            let shape_id = body_ctx.source.object_id("shape", &source_path)?;
            let raw_shape_type = if facts.has_cust_geom {
                "custom".to_owned()
            } else if let Some(prst) = facts.shape_type.clone() {
                prst
            } else if facts.has_txbx {
                "rect".to_owned()
            } else {
                "unknown".to_owned()
            };
            let parsed_w = facts
                .width
                .as_deref()
                .map(|cx| emu_non_negative_to_points(cx, "shape width"))
                .transpose()?;
            let parsed_h = facts
                .height
                .as_deref()
                .map(|cy| emu_non_negative_to_points(cy, "shape height"))
                .transpose()?;
            let supported_primitive = matches!(
                raw_shape_type.as_str(),
                "line" | "rect" | "roundRect" | "ellipse"
            );
            let valid_geometry = match (raw_shape_type.as_str(), parsed_w, parsed_h) {
                ("line", Some(w), Some(h)) => (w > 0.0 || h > 0.0) && w >= 0.0 && h >= 0.0,
                ("rect" | "roundRect" | "ellipse", Some(w), Some(h)) => w > 0.0 && h > 0.0,
                _ => false,
            };
            let projectable = supported_primitive
                && valid_geometry
                && !facts.has_cust_geom
                && !facts.has_rotation
                && !facts.has_unsupported_effect;
            rewrite_shape_textbox_blocks(
                &mut facts.textbox_blocks,
                shape_id,
                &source_path,
                body_ctx.source,
                &mut facts.textbox_warnings,
            )?;
            body_ctx.warnings.extend(facts.textbox_warnings);
            if !projectable {
                body_ctx.warnings.push(Diagnostic {
                    code: "DOCX_SHAPE_VISUAL_OMITTED".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "DrawingML shape {shape_id} ({raw_shape_type}) is preserved without visual projection"
                    ),
                    effect: "the shape's complex geometry, effects, or transform are not visually projected; its structural identity remains available as a shape".to_owned(),
                    object: Some(shape_id),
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
                        shape_type: raw_shape_type,
                        label: alt_text,
                        width_pt: None,
                        height_pt: None,
                        fill_argb: None,
                        stroke_argb: None,
                        stroke_width_pt: None,
                        corner_radius_pt: None,
                        floating: None,
                        blocks: facts.textbox_blocks,
                    }),
                });
                continue;
            }
            let shape_w = parsed_w.unwrap_or(0.0);
            let shape_h = parsed_h.unwrap_or(0.0);
            let fill_argb = if raw_shape_type == "line" || facts.no_fill {
                None
            } else {
                facts.fill_argb
            };
            let stroke_argb = if facts.stroke_no_fill {
                None
            } else if let Some(color) = facts.stroke_argb {
                Some(color)
            } else if raw_shape_type == "line" || facts.has_ln {
                Some(0xFF00_0000)
            } else {
                None
            };
            let stroke_width_pt = if stroke_argb.is_some() {
                Some(facts.stroke_width_pt.unwrap_or(0.75))
            } else {
                None
            };
            let corner_radius_pt = if raw_shape_type == "roundRect" {
                let ratio = facts.round_adj_ratio.unwrap_or(1.0 / 6.0);
                Some((shape_w.min(shape_h) * ratio).max(0.0))
            } else {
                None
            };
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
                    shape_type: raw_shape_type,
                    label: alt_text,
                    width_pt: Some(shape_w),
                    height_pt: Some(shape_h),
                    fill_argb,
                    stroke_argb,
                    stroke_width_pt,
                    corner_radius_pt,
                    floating,
                    blocks: facts.textbox_blocks,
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
                                   order: u32,
                                   floating: Option<FloatingAnchor>|
             -> Result<(), DocsightError> {
                let source_path = format!("{doc_prefix}::figure[{figure_index}]");
                let figure_id = body_ctx.source.object_id("fig", &source_path)?;
                body_ctx.warnings.push(unresolved(reason, figure_id));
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
                        floating,
                    }),
                });
                Ok(())
            };
            let Some((relationship_type, target)) = body_ctx.rels.get(embed) else {
                push_unresolved(
                    body_ctx,
                    &mut figures,
                    format!("drawing references missing relationship {embed}"),
                    *reading_order,
                    floating.clone(),
                )?;
                continue;
            };
            if !relationship_type.ends_with("/image") {
                push_unresolved(
                    body_ctx,
                    &mut figures,
                    format!("drawing relationship {embed} is not an image"),
                    *reading_order,
                    floating.clone(),
                )?;
                continue;
            }
            let Some(normalized_target) = normalize_internal_target(body_ctx.doc_dir, target)
            else {
                push_unresolved(
                    body_ctx,
                    &mut figures,
                    format!("invalid internal image relationship target: {target}"),
                    *reading_order,
                    floating.clone(),
                )?;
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
                            floating.clone(),
                        )?;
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
                            floating.clone(),
                        )?;
                        continue;
                    }
                    None
                }
            };
            let res_id = body_ctx.source.object_id("res", resource_target)?;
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

        let source_path = format!("{doc_prefix}::figure[{figure_index}]");
        figures.push(Block {
            id: body_ctx.source.object_id("fig", &source_path)?,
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
                floating,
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

fn emu_non_negative_to_points(value: &str, field: &str) -> Result<f32, DocsightError> {
    let emu = value
        .parse::<u32>()
        .map_err(|_| DocsightError::MalformedDocument {
            message: format!("{field} is not a supported non-negative EMU value: {value}"),
        })?;
    Ok(emu as f32 / 12_700.0)
}

fn emu_signed_to_points(value: &str, field: &str) -> Result<f32, DocsightError> {
    let emu = value
        .parse::<i64>()
        .map_err(|_| DocsightError::MalformedDocument {
            message: format!("{field} is not a valid EMU integer: {value}"),
        })?;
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
            object: Some(figure.id),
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

#[allow(clippy::too_many_arguments)]
fn register_part_image(
    embed: &str,
    owner_dir: &str,
    rels: &BTreeMap<String, (String, String)>,
    source: &DocumentSource,
    media_policy: MediaPolicy,
    media_paths: &BTreeSet<String>,
    binary_part_digests: &BTreeMap<String, String>,
    resources: &mut Vec<Resource>,
    owner_object: ObjectId,
    warnings: &mut Vec<Diagnostic>,
) -> Result<Option<String>, DocsightError> {
    let Some((rel_type, target)) = rels.get(embed) else {
        warnings.push(Diagnostic {
            code: "DOCX_IMAGE_UNRESOLVED".to_owned(),
            severity: DiagnosticSeverity::Warning,
            message: format!("image relationship {embed} is unresolved: missing relationship"),
            effect: "text and structure remain exact; the referenced image is unavailable"
                .to_owned(),
            object: Some(owner_object),
            page: None,
            occurrences: None,
        });
        return Ok(None);
    };
    if !rel_type.ends_with("/image") {
        warnings.push(Diagnostic {
            code: "DOCX_IMAGE_UNRESOLVED".to_owned(),
            severity: DiagnosticSeverity::Warning,
            message: format!("image relationship {embed} is not an image"),
            effect: "text and structure remain exact; the referenced image is unavailable"
                .to_owned(),
            object: Some(owner_object),
            page: None,
            occurrences: None,
        });
        return Ok(None);
    }
    let Some(normalized_target) = normalize_internal_target(owner_dir, target) else {
        warnings.push(Diagnostic {
            code: "DOCX_IMAGE_UNRESOLVED".to_owned(),
            severity: DiagnosticSeverity::Warning,
            message: format!("invalid internal image relationship target: {target}"),
            effect: "text and structure remain exact; the referenced image is unavailable"
                .to_owned(),
            object: Some(owner_object),
            page: None,
            occurrences: None,
        });
        return Ok(None);
    };
    let content_sha256 = match media_policy {
        MediaPolicy::HashAndLoad => match binary_part_digests.get(&normalized_target) {
            Some(digest) => Some(digest.clone()),
            None => {
                warnings.push(Diagnostic {
                    code: "DOCX_IMAGE_UNRESOLVED".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "image relationship {embed} targets missing part {normalized_target}"
                    ),
                    effect: "text and structure remain exact; the referenced image is unavailable"
                        .to_owned(),
                    object: Some(owner_object),
                    page: None,
                    occurrences: None,
                });
                return Ok(None);
            }
        },
        MediaPolicy::Skip | MediaPolicy::MetadataOnly => {
            if !media_paths.contains(&normalized_target) {
                warnings.push(Diagnostic {
                    code: "DOCX_IMAGE_UNRESOLVED".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "image relationship {embed} targets missing part {normalized_target}"
                    ),
                    effect: "text and structure remain exact; the referenced image is unavailable"
                        .to_owned(),
                    object: Some(owner_object),
                    page: None,
                    occurrences: None,
                });
                return Ok(None);
            }
            None
        }
    };
    let res_id = source.object_id("res", &normalized_target)?;
    if !resources.iter().any(|r| r.id == res_id) {
        resources.push(Resource {
            id: res_id,
            kind: ResourceKind::Image,
            name: embed.to_owned(),
            target: normalized_target.clone(),
            mime_type: guess_mime_type(target),
            content_sha256,
        });
    }
    Ok(Some(normalized_target))
}

#[allow(clippy::too_many_arguments)]
fn parse_notes<R: BufRead>(
    reader: &mut XmlReader<R>,
    part_path: &str,
    owner_dir: &str,
    rels: &BTreeMap<String, (String, String)>,
    source: &DocumentSource,
    tag_name: &str,
    note_kind: NoteKind,
    reading_order: &mut u32,
    note_anchors: &BTreeMap<String, String>,
    media_policy: MediaPolicy,
    media_paths: &BTreeSet<String>,
    binary_part_digests: &BTreeMap<String, String>,
    binary_part_formats: &BTreeMap<String, String>,
    resources: &mut Vec<Resource>,
    links: &mut Vec<Hyperlink>,
    warnings: &mut Vec<Diagnostic>,
) -> Result<Vec<Block>, DocsightError> {
    let mut blocks = Vec::new();
    let part_prefix = format!("/{part_path}");
    let mut note_depth = 0_usize;
    let mut note_id: Option<String> = None;
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current_p: Option<String> = None;
    let mut del_depth = 0_usize;
    let mut fld_skip_depth = 0_usize;
    let mut in_t = false;
    let mut note_links: Vec<(String, String)> = Vec::new();
    let mut link_stack: Vec<(Option<String>, String, usize)> = Vec::new();
    let mut note_embeds: Vec<String> = Vec::new();
    let mut link_counter = 0_usize;
    loop {
        let (el, is_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::Text(chunk) => {
                if in_t && del_depth == 0 && fld_skip_depth == 0 {
                    if let Some(p) = current_p.as_mut() {
                        p.push_str(&chunk);
                    }
                    for (_, text, _) in &mut link_stack {
                        text.push_str(&chunk);
                    }
                }
                continue;
            }
            XmlEvent::End { name, .. } => {
                if note_depth > 0 {
                    if name.has_name(W_NS, "t") {
                        in_t = false;
                    }
                    if name.has_name(W_NS, "del") || name.has_name(W_NS, "moveFrom") {
                        del_depth = del_depth.saturating_sub(1);
                    }
                    if fld_skip_depth > 0 && name.local == "fldSimple" {
                        fld_skip_depth -= 1;
                    }
                    for (_, _, depth) in &mut link_stack {
                        *depth = depth.saturating_sub(1);
                    }
                    if link_stack.last().is_some_and(|(_, _, depth)| *depth == 0)
                        && let Some((Some(target), text, _)) = link_stack.pop()
                        && !text.trim().is_empty()
                    {
                        note_links.push((target, text));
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
                        let source_path = format!("{part_prefix}::{tag_name}[{id}]");
                        let note_object_id = source.object_id(
                            match note_kind {
                                NoteKind::Footnote => "fn",
                                NoteKind::Endnote => "en",
                            },
                            &source_path,
                        )?;
                        for (target, text) in note_links.drain(..) {
                            link_counter += 1;
                            let link_path = format!("{source_path}/link[{link_counter}]");
                            links.push(Hyperlink {
                                id: source.object_id("lnk", &link_path)?,
                                text,
                                is_external: !target.starts_with('#'),
                                target,
                                page: None,
                                bbox: None,
                                anchor_path: Some(source_path.clone()),
                                source: SourceSpan::new(link_path),
                            });
                        }
                        for embed in note_embeds.drain(..) {
                            if let Some(target) = register_part_image(
                                &embed,
                                owner_dir,
                                rels,
                                source,
                                media_policy,
                                media_paths,
                                binary_part_digests,
                                resources,
                                note_object_id,
                                warnings,
                            )? && media_policy == MediaPolicy::HashAndLoad
                                && let Some(format) = binary_part_formats.get(&target)
                                && !matches!(format.as_str(), "png" | "jpeg")
                            {
                                warnings.push(Diagnostic {
                                    code: "DOCX_IMAGE_RASTER_UNAVAILABLE".to_owned(),
                                    severity: DiagnosticSeverity::Warning,
                                    message: format!(
                                        "embedded {format} image in {source_path} cannot be rasterized by the selected image decoder"
                                    ),
                                    effect: "rendering this image fails explicitly; no replacement pixels are produced".to_owned(),
                                    object: Some(note_object_id),
                                    page: None,
                                    occurrences: None,
                                });
                            }
                        }
                        push_note(
                            &mut blocks,
                            source,
                            &part_prefix,
                            tag_name,
                            note_kind,
                            reading_order,
                            note_anchors,
                            &id,
                            &paragraphs,
                        )?;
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
                            &part_prefix,
                            tag_name,
                            note_kind,
                            reading_order,
                            note_anchors,
                            &id,
                            &[],
                        )?;
                    }
                } else {
                    note_depth = 1;
                    note_id = id;
                    paragraphs.clear();
                    note_links.clear();
                    note_embeds.clear();
                    link_stack.clear();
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

        let mut started_link = false;
        if el.has_name(W_NS, "hyperlink") && !is_empty {
            let target = if let Some(r_id) = el.attr(R_NS, "id") {
                rels.get(r_id).map(|(_, t)| t.clone())
            } else {
                el.attr_ns_or_local(W_NS, "anchor").map(|a| format!("#{a}"))
            };
            link_stack.push((target, String::new(), 1));
            started_link = true;
        } else if el.name.local == "blip"
            && let Some(embed) = el.attr(R_NS, "embed")
        {
            note_embeds.push(embed.to_owned());
        }

        if current_p.is_some() {
            let enters_del = el.has_name(W_NS, "del") || el.has_name(W_NS, "moveFrom");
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
            if !link_stack.is_empty() {
                let skip = usize::from(started_link);
                let len = link_stack.len();
                for (_, _, depth) in &mut link_stack[..len - skip] {
                    *depth += 1;
                }
            }
            note_depth += 1;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_note(
    blocks: &mut Vec<Block>,
    source: &DocumentSource,
    part_prefix: &str,
    tag_name: &str,
    note_kind: NoteKind,
    reading_order: &mut u32,
    note_anchors: &BTreeMap<String, String>,
    id: &str,
    paragraphs: &[String],
) -> Result<(), DocsightError> {
    let text = paragraphs.join("\n");
    if text.trim().is_empty() {
        return Ok(());
    }
    *reading_order += 1;
    let prefix = match note_kind {
        NoteKind::Footnote => "fn",
        NoteKind::Endnote => "en",
    };
    let source_path = format!("{part_prefix}::{tag_name}[{id}]");
    let anchor_path = note_anchors.get(id).cloned();
    blocks.push(Block {
        id: source.object_id(prefix, &source_path)?,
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
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn parse_comments<R: BufRead>(
    reader: &mut XmlReader<R>,
    part_path: &str,
    owner_dir: &str,
    rels: &BTreeMap<String, (String, String)>,
    source: &DocumentSource,
    comment_anchors: &BTreeMap<String, String>,
    media_policy: MediaPolicy,
    media_paths: &BTreeSet<String>,
    binary_part_digests: &BTreeMap<String, String>,
    binary_part_formats: &BTreeMap<String, String>,
    resources: &mut Vec<Resource>,
    links: &mut Vec<Hyperlink>,
    warnings: &mut Vec<Diagnostic>,
) -> Result<Vec<Comment>, DocsightError> {
    let mut comments = Vec::new();
    let part_prefix = format!("/{part_path}");
    let mut depth = 0_usize;
    let mut current_meta: Option<(String, Option<String>, Option<String>)> = None;
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current_p: Option<String> = None;
    let mut del_depth = 0_usize;
    let mut fld_skip_depth = 0_usize;
    let mut in_t = false;
    let mut comment_links: Vec<(String, String)> = Vec::new();
    let mut link_stack: Vec<(Option<String>, String, usize)> = Vec::new();
    let mut comment_embeds: Vec<String> = Vec::new();
    let mut link_counter = 0_usize;
    loop {
        let (el, is_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::Text(chunk) => {
                if in_t && del_depth == 0 && fld_skip_depth == 0 {
                    if let Some(p) = current_p.as_mut() {
                        p.push_str(&chunk);
                    }
                    for (_, text, _) in &mut link_stack {
                        text.push_str(&chunk);
                    }
                }
                continue;
            }
            XmlEvent::End { name, .. } => {
                if depth > 0 {
                    if name.has_name(W_NS, "t") {
                        in_t = false;
                    }
                    if name.has_name(W_NS, "del") || name.has_name(W_NS, "moveFrom") {
                        del_depth = del_depth.saturating_sub(1);
                    }
                    if fld_skip_depth > 0 && name.local == "fldSimple" {
                        fld_skip_depth -= 1;
                    }
                    for (_, _, link_depth) in &mut link_stack {
                        *link_depth = link_depth.saturating_sub(1);
                    }
                    if link_stack
                        .last()
                        .is_some_and(|(_, _, link_depth)| *link_depth == 0)
                        && let Some((Some(target), text, _)) = link_stack.pop()
                        && !text.trim().is_empty()
                    {
                        comment_links.push((target, text));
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
                        let source_path = format!("{part_prefix}::comment[{id}]");
                        let cmt_id = source.object_id("cmt", &source_path)?;
                        for (target, text) in comment_links.drain(..) {
                            link_counter += 1;
                            let link_path = format!("{source_path}/link[{link_counter}]");
                            links.push(Hyperlink {
                                id: source.object_id("lnk", &link_path)?,
                                text,
                                is_external: !target.starts_with('#'),
                                target,
                                page: None,
                                bbox: None,
                                anchor_path: comment_anchors.get(&id).cloned(),
                                source: SourceSpan::new(link_path),
                            });
                        }
                        for embed in comment_embeds.drain(..) {
                            if let Some(target) = register_part_image(
                                &embed,
                                owner_dir,
                                rels,
                                source,
                                media_policy,
                                media_paths,
                                binary_part_digests,
                                resources,
                                cmt_id,
                                warnings,
                            )? && media_policy == MediaPolicy::HashAndLoad
                                && let Some(format) = binary_part_formats.get(&target)
                                && !matches!(format.as_str(), "png" | "jpeg")
                            {
                                warnings.push(Diagnostic {
                                    code: "DOCX_IMAGE_RASTER_UNAVAILABLE".to_owned(),
                                    severity: DiagnosticSeverity::Warning,
                                    message: format!(
                                        "embedded {format} image in {source_path} cannot be rasterized by the selected image decoder"
                                    ),
                                    effect: "rendering this image fails explicitly; no replacement pixels are produced".to_owned(),
                                    object: Some(cmt_id),
                                    page: None,
                                    occurrences: None,
                                });
                            }
                        }
                        comments.push(Comment {
                            id: cmt_id,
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
                        let source_path = format!("{part_prefix}::comment[{id}]");
                        comments.push(Comment {
                            id: source.object_id("cmt", &source_path)?,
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
                    comment_links.clear();
                    comment_embeds.clear();
                    link_stack.clear();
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

        let mut started_link = false;
        if el.has_name(W_NS, "hyperlink") && !is_empty {
            let target = if let Some(r_id) = el.attr(R_NS, "id") {
                rels.get(r_id).map(|(_, t)| t.clone())
            } else {
                el.attr_ns_or_local(W_NS, "anchor").map(|a| format!("#{a}"))
            };
            link_stack.push((target, String::new(), 1));
            started_link = true;
        } else if el.name.local == "blip"
            && let Some(embed) = el.attr(R_NS, "embed")
        {
            comment_embeds.push(embed.to_owned());
        }

        if current_p.is_some() {
            let enters_del = el.has_name(W_NS, "del") || el.has_name(W_NS, "moveFrom");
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
            if !link_stack.is_empty() {
                let skip = usize::from(started_link);
                let len = link_stack.len();
                for (_, _, link_depth) in &mut link_stack[..len - skip] {
                    *link_depth += 1;
                }
            }
            depth += 1;
        }
    }
}

fn build_unknown_body_element(
    raw_tag: String,
    child_names: BTreeSet<String>,
    index: u32,
    source: &DocumentSource,
    doc_prefix: &str,
    reading_order: u32,
    warnings: &mut Vec<Diagnostic>,
) -> Result<Block, DocsightError> {
    let details = if child_names.is_empty() {
        None
    } else {
        Some(child_names.into_iter().collect::<Vec<_>>().join(", "))
    };
    let source_path = format!("{doc_prefix}::body/{raw_tag}[{index}]");
    let id = source.object_id("unk", &source_path)?;
    warnings.push(Diagnostic {
        code: "DOCX_BODY_ELEMENT_UNSUPPORTED".to_owned(),
        severity: DiagnosticSeverity::Warning,
        message: format!(
            "body element {raw_tag} was not interpreted and is preserved as an opaque node"
        ),
        effect: "the element content is retained without semantic interpretation".to_owned(),
        object: Some(id),
        page: None,
        occurrences: None,
    });
    Ok(Block {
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
    })
}

fn simple_field_placeholder(el: &StartElement) -> Option<&'static str> {
    el.attr_any_local("instr")
        .and_then(crate::sections::field_placeholder)
}

fn is_page_break_element(el: &StartElement) -> bool {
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

pub(crate) fn count_element_rounded_measures(el: &StartElement) -> usize {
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
    el: &StartElement,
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
    el: &StartElement,
) -> Result<(), DocsightError> {
    if el.name.namespace.as_deref() != Some(W_NS) {
        return Ok(());
    }
    match el.name.local.as_str() {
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

fn parse_border_element(
    el: &StartElement,
    theme: &Theme,
) -> Result<Option<CellBorder>, DocsightError> {
    let style = el.attr(W_NS, "val").unwrap_or("single");
    match style {
        "nil" | "none" => Ok(None),
        "single" | "thick" | "double" | "dotted" | "dashed" => {
            let raw = el
                .attr(W_NS, "sz")
                .unwrap_or("4")
                .parse::<u32>()
                .map_err(|_| DocsightError::MalformedDocument {
                    message: "border size must be an unsigned integer".to_owned(),
                })?;
            let color = if let Some(val) = el.attr(W_NS, "color").filter(|c| *c != "auto") {
                parse_argb(val)?
            } else if let Some(slot) = el.attr(W_NS, "themeColor") {
                theme
                    .resolve_color(
                        slot,
                        el.attr(W_NS, "themeTint"),
                        el.attr(W_NS, "themeShade"),
                    )
                    .unwrap_or(0xff000000)
            } else {
                0xff000000
            };
            Ok(Some(CellBorder {
                width_pt: raw as f32 / 8.0,
                color_argb: color,
            }))
        }
        _ => Err(DocsightError::UnsupportedFeature {
            feature: format!("DOCX table border style {style}"),
        }),
    }
}

fn apply_run_format_child(
    format: &mut RunFormat,
    el: &StartElement,
    theme: &Theme,
) -> Result<(), DocsightError> {
    if el.name.namespace.as_deref() != Some(W_NS) {
        return Ok(());
    }
    match el.name.local.as_str() {
        "rFonts" => {
            let latin = el
                .attr(W_NS, "ascii")
                .or_else(|| el.attr(W_NS, "hAnsi"))
                .map(str::to_owned)
                .or_else(|| {
                    el.attr(W_NS, "asciiTheme")
                        .or_else(|| el.attr(W_NS, "hAnsiTheme"))
                        .and_then(|t| theme.resolve_font(t))
                        .map(str::to_owned)
                });
            if latin.is_some() {
                format.font_family = latin;
            }
            let ea = el
                .attr(W_NS, "eastAsia")
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    el.attr(W_NS, "eastAsiaTheme")
                        .and_then(|t| theme.resolve_font(t))
                        .map(str::to_owned)
                });
            if ea.is_some() {
                format.font_family_ea = ea;
            }
            let cs = el
                .attr(W_NS, "cs")
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    el.attr(W_NS, "csTheme")
                        .and_then(|t| theme.resolve_font(t))
                        .map(str::to_owned)
                });
            if cs.is_some() {
                format.font_family_cs = cs;
            }
        }
        "color" => {
            if let Some(value) = el.attr(W_NS, "val")
                && value != "auto"
            {
                format.color_argb = Some(parse_argb(value)?);
            } else if let Some(slot) = el.attr(W_NS, "themeColor")
                && let Some(resolved) = theme.resolve_color(
                    slot,
                    el.attr(W_NS, "themeTint"),
                    el.attr(W_NS, "themeShade"),
                )
            {
                format.color_argb = Some(resolved);
            }
        }
        "sz" => {
            format.font_size_pt = Some(parse_half_point_size_val(el.attr(W_NS, "val"))?);
        }
        "szCs" => {
            format.font_size_cs_pt = Some(parse_half_point_size_val(el.attr(W_NS, "val"))?);
        }
        "b" => {
            format.bold = Some(on_off_value(el.attr(W_NS, "val")));
        }
        "bCs" => {
            format.bold_cs = Some(on_off_value(el.attr(W_NS, "val")));
        }
        "i" => {
            format.italic = Some(on_off_value(el.attr(W_NS, "val")));
        }
        "iCs" => {
            format.italic_cs = Some(on_off_value(el.attr(W_NS, "val")));
        }
        "u" => {
            format.underline = Some(el.attr(W_NS, "val") != Some("none"));
        }
        "strike" | "dstrike" => {
            format.strike = Some(on_off_value(el.attr(W_NS, "val")));
        }
        "caps" => {
            format.caps = Some(on_off_value(el.attr(W_NS, "val")));
        }
        "smallCaps" => {
            format.small_caps = Some(on_off_value(el.attr(W_NS, "val")));
        }
        "vanish" => {
            format.vanish = Some(on_off_value(el.attr(W_NS, "val")));
        }
        "highlight" => {
            if let Some(val) = el.attr(W_NS, "val")
                && val != "none"
            {
                format.highlight = Some(val.to_owned());
            }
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

fn stream_paragraph_properties<R: BufRead>(
    reader: &mut XmlReader<R>,
    is_empty: bool,
    allow_sect_pr: bool,
    theme: &Theme,
    rounded_measures: &mut usize,
) -> Result<(ParagraphProps, Option<SectionSpec>), DocsightError> {
    let mut props = ParagraphProps::default();
    if is_empty {
        return Ok((props, None));
    }
    let mut section_spec = None;
    let mut depth = 1_usize;
    let mut in_num_pr = false;
    let mut in_p_bdr = false;
    let mut in_tabs = false;
    loop {
        let (el, child_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { name, .. } => {
                if depth == 2 {
                    if name.has_name(W_NS, "numPr") {
                        in_num_pr = false;
                    } else if name.has_name(W_NS, "pBdr") {
                        in_p_bdr = false;
                    } else if name.has_name(W_NS, "tabs") {
                        in_tabs = false;
                    }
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
            match el.name.local.as_str() {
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
                "pBdr" => {
                    if props.paragraph_format.borders.is_none() {
                        props.paragraph_format.borders = Some([None; 4]);
                    }
                    if !child_empty {
                        in_p_bdr = true;
                    }
                }
                "tabs" => {
                    if !child_empty {
                        in_tabs = true;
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
        } else if depth == 2 && in_p_bdr && el.name.namespace.as_deref() == Some(W_NS) {
            let side = match el.name.local.as_str() {
                "top" => Some(0),
                "right" | "end" => Some(1),
                "bottom" => Some(2),
                "left" | "start" => Some(3),
                _ => None,
            };
            if let (Some(idx), Some(borders)) = (side, props.paragraph_format.borders.as_mut()) {
                borders[idx] = parse_border_element(&el, theme)?;
            }
        } else if depth == 2
            && in_tabs
            && el.has_name(W_NS, "tab")
            && let Some(pos_raw) = el.attr(W_NS, "pos")
        {
            let position_pt = twips_to_points(pos_raw, "tab stop position")?;
            let alignment = match el.attr(W_NS, "val").unwrap_or("left") {
                "center" => TabAlignment::Center,
                "right" | "end" => TabAlignment::Right,
                "decimal" => TabAlignment::Decimal,
                "clear" => TabAlignment::Clear,
                _ => TabAlignment::Left,
            };
            let leader = el
                .attr(W_NS, "leader")
                .filter(|v| *v != "none")
                .map(str::to_owned);
            props.paragraph_format.tab_stops.push(TabStop {
                position_pt,
                alignment,
                leader,
            });
        } else if depth == 2
            && in_num_pr
            && el.name.namespace.as_deref() == Some(W_NS)
            && let Some(num) = props.numbering.as_mut()
        {
            match el.name.local.as_str() {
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

fn stream_run_properties<R: BufRead>(
    reader: &mut XmlReader<R>,
    is_empty: bool,
    theme: &Theme,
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
                apply_run_format_child(&mut format, &el, theme)?;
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
    is_header: Option<bool>,
    cant_split: Option<bool>,
    row_height: Option<RowHeight>,
    grid_span: Option<u32>,
    v_merge: Option<Option<String>>,
    tbl_style: Option<String>,
    tbl_look: Option<TableLook>,
}

fn stream_cell_format_patch<R: BufRead>(
    reader: &mut XmlReader<R>,
    is_empty: bool,
    theme: &Theme,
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
            match el.name.local.as_str() {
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
                    if let Some(fill) = el.attr(W_NS, "fill").filter(|f| *f != "auto") {
                        out.patch.fill = Some(parse_argb(fill)?);
                    } else if let Some(slot) = el.attr(W_NS, "themeFill")
                        && let Some(color) = theme.resolve_color(
                            slot,
                            el.attr(W_NS, "themeFillTint"),
                            el.attr(W_NS, "themeFillShade"),
                        )
                    {
                        out.patch.fill = Some(color);
                    }
                }
                "vAlign" => {
                    if let Some(val) = el.attr(W_NS, "val") {
                        out.patch.vertical_alignment = match val {
                            "top" => Some(VerticalAlignment::Top),
                            "center" => Some(VerticalAlignment::Center),
                            "bottom" => Some(VerticalAlignment::Bottom),
                            _ => None,
                        };
                    }
                }
                "tblHeader" => {
                    out.is_header = Some(on_off_value(el.attr(W_NS, "val")));
                }
                "cantSplit" => {
                    out.cant_split = Some(on_off_value(el.attr(W_NS, "val")));
                }
                "trHeight" => {
                    if let Some(raw) = el.attr(W_NS, "val") {
                        let height_pt = twips_to_points(raw, "table row height")?;
                        if height_pt > 0.0 {
                            let exact = el.attr(W_NS, "hRule") == Some("exact");
                            out.row_height = Some(RowHeight { height_pt, exact });
                        }
                    }
                }
                "tblLook" => {
                    out.tbl_look = Some(TableLook::from_element(&el));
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
                    let index = match el.name.local.as_str() {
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
                    let index = match el.name.local.as_str() {
                        "top" => Some(0),
                        "right" => Some(1),
                        "bottom" => Some(2),
                        "left" => Some(3),
                        "insideH" => Some(4),
                        "insideV" => Some(5),
                        _ => None,
                    };
                    if let Some(idx) = index {
                        out.patch.borders[idx] = Some(parse_border_element(&el, theme)?);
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
    format.vertical_alignment = patch.vertical_alignment.or(format.vertical_alignment);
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
    if let Some(src_borders) = source.borders {
        let mut merged = target.borders.unwrap_or([None; 4]);
        for (dst, src) in merged.iter_mut().zip(src_borders) {
            if src.is_some() {
                *dst = src;
            }
        }
        target.borders = Some(merged);
    }
    if !source.tab_stops.is_empty() {
        target.tab_stops = source.tab_stops.clone();
    }
}

fn merge_run_format(target: &mut RunFormat, source: &RunFormat) {
    if source.font_family.is_some() {
        target.font_family = source.font_family.clone();
    }
    if source.font_family_ea.is_some() {
        target.font_family_ea = source.font_family_ea.clone();
    }
    if source.font_family_cs.is_some() {
        target.font_family_cs = source.font_family_cs.clone();
    }
    target.font_size_pt = source.font_size_pt.or(target.font_size_pt);
    target.font_size_cs_pt = source.font_size_cs_pt.or(target.font_size_cs_pt);
    target.bold = source.bold.or(target.bold);
    target.bold_cs = source.bold_cs.or(target.bold_cs);
    target.italic = source.italic.or(target.italic);
    target.italic_cs = source.italic_cs.or(target.italic_cs);
    target.color_argb = source.color_argb.or(target.color_argb);
    target.underline = source.underline.or(target.underline);
    target.strike = source.strike.or(target.strike);
    target.caps = source.caps.or(target.caps);
    target.small_caps = source.small_caps.or(target.small_caps);
    target.vanish = source.vanish.or(target.vanish);
    if source.highlight.is_some() {
        target.highlight = source.highlight.clone();
    }
}

fn merge_cell_patch(target: &mut CellFormatPatch, source: &CellFormatPatch) {
    for (dst, src) in target.padding.iter_mut().zip(source.padding) {
        if src.is_some() {
            *dst = src;
        }
    }
    for (dst, src) in target.borders.iter_mut().zip(source.borders) {
        if src.is_some() {
            *dst = src;
        }
    }
    if source.fill.is_some() {
        target.fill = source.fill;
    }
    if source.vertical_alignment.is_some() {
        target.vertical_alignment = source.vertical_alignment;
    }
}

fn parse_styles_and_defaults<R: BufRead>(
    reader: &mut XmlReader<R>,
    theme: &Theme,
    rounded_measures: &mut usize,
) -> Result<(ResolvedStyles, ParagraphDefaults), DocsightError> {
    let mut raw_styles: BTreeMap<String, StyleDefinition> = BTreeMap::new();
    let mut defaults = ParagraphDefaults::default();
    let mut depth = 0_usize;
    let mut in_doc_defaults = false;
    let mut default_section = "";
    let mut active_style: Option<(String, StyleDefinition)> = None;
    let mut active_tbl_style_pr: Option<String> = None;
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
                if depth == 3 && name.has_name(W_NS, "tblStylePr") {
                    active_tbl_style_pr = None;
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
                    stream_paragraph_properties(reader, is_empty, false, theme, rounded_measures)?;
                defaults.paragraph_format = props.paragraph_format;
                defaults.layout_flags = props.layout_flags;
                continue;
            } else if default_section == "r" && el.name.local == "rPr" {
                let (_, fmt) = stream_run_properties(reader, is_empty, theme, rounded_measures)?;
                defaults.run_format = fmt;
                continue;
            }
        } else if depth == 2 && active_style.is_some() && el.name.namespace.as_deref() == Some(W_NS)
        {
            match el.name.local.as_str() {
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
                        reader,
                        is_empty,
                        false,
                        theme,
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
                    let (_, fmt) =
                        stream_run_properties(reader, is_empty, theme, rounded_measures)?;
                    if let Some((_, def)) = active_style.as_mut() {
                        def.run_format = fmt;
                    }
                    continue;
                }
                "tcPr" => {
                    let table_props =
                        stream_cell_format_patch(reader, is_empty, theme, rounded_measures)?;
                    if let Some((_, def)) = active_style.as_mut() {
                        def.tc_patch = Some(table_props.patch);
                    }
                    continue;
                }
                "tblPr" => {
                    let table_props =
                        stream_cell_format_patch(reader, is_empty, theme, rounded_measures)?;
                    if let Some((_, def)) = active_style.as_mut() {
                        def.tbl_patch = Some(table_props.patch);
                    }
                    continue;
                }
                "trPr" => {
                    let table_props =
                        stream_cell_format_patch(reader, is_empty, theme, rounded_measures)?;
                    if let Some((_, def)) = active_style.as_mut() {
                        def.tr_patch.merge(TableRowStylePatch {
                            is_header: table_props.is_header,
                            cant_split: table_props.cant_split,
                            row_height: table_props.row_height,
                        });
                    }
                    continue;
                }
                "tblStylePr" => {
                    if !is_empty && let Some(cond_type) = el.attr(W_NS, "type") {
                        active_tbl_style_pr = Some(cond_type.to_owned());
                    }
                }
                _ => {}
            }
        } else if depth == 3
            && let (Some((_, def)), Some(cond_type)) =
                (active_style.as_mut(), active_tbl_style_pr.as_deref())
            && el.name.namespace.as_deref() == Some(W_NS)
            && matches!(el.name.local.as_str(), "tcPr" | "tblPr" | "trPr")
        {
            let table_props = stream_cell_format_patch(reader, is_empty, theme, rounded_measures)?;
            if el.name.local == "trPr" {
                let row_patch = TableRowStylePatch {
                    is_header: table_props.is_header,
                    cant_split: table_props.cant_split,
                    row_height: table_props.row_height,
                };
                if !row_patch.is_empty() {
                    let entry = def
                        .tbl_style_tr_prs
                        .entry(cond_type.to_owned())
                        .or_default();
                    entry.merge(row_patch);
                }
            } else if !table_props.patch.is_empty() {
                let entry = def.tbl_style_prs.entry(cond_type.to_owned()).or_default();
                merge_cell_patch(entry, &table_props.patch);
            }
            continue;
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
        map.insert(style_id.clone(), Arc::new(resolved));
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
    for (key, def) in &chain {
        if heading_level.is_none() {
            heading_level = def
                .outline_level
                .or_else(|| def.name.as_deref().and_then(heading_level_from_label))
                .or_else(|| heading_level_from_label(key));
        }
    }
    if heading_level.is_none() {
        heading_level = missing_parent.and_then(heading_level_from_label);
    }

    let mut paragraph_format = ParagraphFormat::default();
    let mut layout_flags = StyleLayoutFlags::default();
    let mut run_format = RunFormat::default();
    let mut cell_format_chain = Vec::new();
    let mut tr_patch = TableRowStylePatch::default();
    let mut tbl_style_prs: BTreeMap<String, CellFormatPatch> = BTreeMap::new();
    let mut tbl_style_tr_prs: BTreeMap<String, TableRowStylePatch> = BTreeMap::new();
    for (_, def) in chain.iter().rev() {
        merge_paragraph_format(&mut paragraph_format, &def.paragraph_format);
        layout_flags.merge(def.layout_flags);
        merge_run_format(&mut run_format, &def.run_format);
        if let Some(patch) = def.tbl_patch.as_ref()
            && !patch.is_empty()
        {
            cell_format_chain.push(patch.clone());
        }
        if let Some(patch) = def.tc_patch.as_ref()
            && !patch.is_empty()
        {
            cell_format_chain.push(patch.clone());
        }
        tr_patch.merge(def.tr_patch);
        for (cond_type, patch) in &def.tbl_style_prs {
            let entry = tbl_style_prs.entry(cond_type.clone()).or_default();
            merge_cell_patch(entry, patch);
        }
        for (cond_type, patch) in &def.tbl_style_tr_prs {
            let entry = tbl_style_tr_prs.entry(cond_type.clone()).or_default();
            entry.merge(*patch);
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
        own_numbering: self_def.and_then(|d| d.numbering.clone()),
        cell_format_chain,
        tr_patch,
        tbl_style_prs,
        tbl_style_tr_prs,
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
    overrides: Vec<(u8, Option<u32>, Option<NumberingLevel>)>,
}

fn parse_numbering<R: BufRead>(
    reader: &mut XmlReader<R>,
    theme: &Theme,
) -> Result<NumberingDefinitions, DocsightError> {
    let mut abstract_numbers: BTreeMap<String, BTreeMap<u8, Arc<NumberingLevel>>> = BTreeMap::new();
    let mut raw_nums: Vec<RawNumberDef> = Vec::new();
    let mut depth = 0_usize;
    let mut current_abstract: Option<(String, BTreeMap<u8, Arc<NumberingLevel>>)> = None;
    let mut current_lvl: Option<(u8, NumberingLevel)> = None;
    let mut current_num: Option<RawNumberDef> = None;
    let mut current_override: Option<(u8, Option<u32>, Option<NumberingLevel>)> = None;
    let mut in_override_lvl = false;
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
                    levels.insert(ilvl, Arc::new(def));
                }
                if depth == 4 && in_override_lvl && name.has_name(W_NS, "lvl") {
                    in_override_lvl = false;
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
                            Arc::new(NumberingLevel {
                                start: 1,
                                ..Default::default()
                            }),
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
                if let Some((_, def)) = current_lvl.as_mut()
                    && apply_numbering_lvl_child(
                        def,
                        &el,
                        reader,
                        is_empty,
                        theme,
                        &mut dummy_rounded,
                    )?
                {
                    continue;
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
                            num.overrides.push((level, None, None));
                        }
                    } else {
                        current_override = Some((level, None, None));
                    }
                }
            } else if depth == 3 && current_override.is_some() {
                if el.name.local == "startOverride"
                    && let Some(value) = el.attr(W_NS, "val")
                {
                    let start =
                        value
                            .parse::<u32>()
                            .map_err(|_| DocsightError::MalformedDocument {
                                message: "numbering start override must be an unsigned integer"
                                    .to_owned(),
                            })?;
                    if let Some((_, start_ov, _)) = current_override.as_mut() {
                        *start_ov = Some(start);
                    }
                } else if el.name.local == "lvl" {
                    let lvl_def = NumberingLevel {
                        start: 1,
                        ..Default::default()
                    };
                    if let Some((_, _, ov_lvl)) = current_override.as_mut() {
                        *ov_lvl = Some(lvl_def);
                    }
                    if !is_empty {
                        in_override_lvl = true;
                    }
                }
            } else if depth == 4
                && in_override_lvl
                && let Some((_, _, Some(def))) = current_override.as_mut()
                && apply_numbering_lvl_child(def, &el, reader, is_empty, theme, &mut dummy_rounded)?
            {
                continue;
            }
        }
        if !is_empty {
            depth += 1;
        }
    }

    let mut numbers = BTreeMap::new();
    let mut levels = BTreeMap::new();
    let mut active_num_ids = Vec::with_capacity(raw_nums.len());
    for raw in raw_nums {
        let Some(abstract_id) = raw.abstract_id else {
            continue;
        };
        numbers.insert(raw.num_id.clone(), abstract_id.clone());
        active_num_ids.push(raw.num_id.clone());
        if let Some(abstract_levels) = abstract_numbers.get(&abstract_id) {
            for (level, definition) in abstract_levels {
                levels.insert((raw.num_id.clone(), *level), Arc::clone(definition));
            }
        }
        for (level, start_override, lvl_override) in raw.overrides {
            if let Some(custom_lvl) = lvl_override {
                levels.insert((raw.num_id.clone(), level), Arc::new(custom_lvl));
            }
            if let Some(start) = start_override {
                let definition = levels
                    .get_mut(&(raw.num_id.clone(), level))
                    .ok_or_else(|| DocsightError::MalformedDocument {
                        message: "numbering start override has no level definition".to_owned(),
                    })?;
                Arc::make_mut(definition).start = start;
            }
        }
    }
    let mut style_links = BTreeMap::new();
    for num_id in active_num_ids {
        if num_id == "0" {
            continue;
        }
        for level in 0..9_u8 {
            if let Some(definition) = levels.get(&(num_id.clone(), level))
                && let Some(p_style) = definition.p_style.as_deref()
            {
                style_links
                    .entry(p_style.to_owned())
                    .or_insert_with(|| (num_id.clone(), level));
            }
        }
    }
    Ok(NumberingDefinitions {
        numbers,
        levels,
        style_links,
    })
}

fn apply_numbering_lvl_child<R: BufRead>(
    def: &mut NumberingLevel,
    el: &StartElement,
    reader: &mut XmlReader<R>,
    is_empty: bool,
    theme: &Theme,
    dummy_rounded: &mut usize,
) -> Result<bool, DocsightError> {
    match el.name.local.as_str() {
        "numFmt" => {
            def.format = el.attr(W_NS, "val").map(str::to_owned);
            Ok(false)
        }
        "lvlText" => {
            def.pattern = el.attr(W_NS, "val").map(str::to_owned);
            Ok(false)
        }
        "pStyle" => {
            def.p_style = el.attr(W_NS, "val").map(str::to_owned);
            Ok(false)
        }
        "isLgl" => {
            def.is_lgl = on_off_value(el.attr(W_NS, "val"));
            Ok(false)
        }
        "lvlRestart" => {
            if let Some(value) = el.attr(W_NS, "val") {
                def.restart_level =
                    Some(
                        value
                            .parse::<u8>()
                            .map_err(|_| DocsightError::MalformedDocument {
                                message: "numbering lvlRestart must be an unsigned integer"
                                    .to_owned(),
                            })?,
                    );
            }
            Ok(false)
        }
        "start" => {
            if let Some(value) = el.attr(W_NS, "val") {
                def.start = value
                    .parse::<u32>()
                    .map_err(|_| DocsightError::MalformedDocument {
                        message: "numbering start must be an unsigned integer".to_owned(),
                    })?;
            }
            Ok(false)
        }
        "rPr" => {
            let (_, fmt) = stream_run_properties(reader, is_empty, theme, dummy_rounded)?;
            def.format_properties = fmt;
            Ok(true)
        }
        "pPr" => {
            let (props, _) =
                stream_paragraph_properties(reader, is_empty, false, theme, dummy_rounded)?;
            def.paragraph_format = props.paragraph_format;
            Ok(true)
        }
        _ => Ok(false),
    }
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
                counters.retain(|(list, level), _| {
                    if list != id || *level <= item.level {
                        return true;
                    }
                    match definitions
                        .levels
                        .get(&(list.clone(), *level))
                        .and_then(|def| def.restart_level)
                    {
                        Some(restart) => item.level >= restart,
                        None => false,
                    }
                });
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
                        let effective_format = match level_definition.format.as_deref() {
                            Some("bullet") => continue,
                            Some("none") => Some("none"),
                            Some(_) if definition.is_lgl => Some("decimal"),
                            other => other,
                        };
                        let text = match effective_format {
                            Some(format) => {
                                docsight_core::format_ooxml_number(number, Some(format))?
                            }
                            None => {
                                return Err(DocsightError::UnsupportedFeature {
                                    feature: "DOCX numbering format None".to_owned(),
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
            BlockContent::Shape(shape) => {
                realize_numbering(&mut shape.blocks, definitions, counters)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn resolve_style_numbering(
    style_id: Option<&str>,
    styles: &ResolvedStyles,
    numbering: &NumberingDefinitions,
) -> Option<NumberingProperties> {
    let mut current = style_id;
    let mut num_id: Option<String> = None;
    let mut level: Option<u8> = None;
    for _ in 0..MAX_STYLE_DEPTH {
        let Some(id) = current else {
            break;
        };
        if let Some(style) = styles.get(id) {
            if let Some(own) = &style.own_numbering {
                if num_id.is_none() {
                    num_id = own.num_id.clone();
                }
                if level.is_none() {
                    level = own.level;
                }
            }
            if num_id.is_none()
                && let Some((linked_num, linked_level)) = numbering.style_links.get(id)
            {
                num_id = Some(linked_num.clone());
                if level.is_none() {
                    level = Some(*linked_level);
                }
            }
            if num_id.is_some() && level.is_some() {
                break;
            }
            current = style.based_on.as_deref();
        } else {
            if num_id.is_none()
                && let Some((linked_num, linked_level)) = numbering.style_links.get(id)
            {
                num_id = Some(linked_num.clone());
                if level.is_none() {
                    level = Some(*linked_level);
                }
            }
            break;
        }
    }
    if num_id.is_none() && level.is_none() {
        None
    } else {
        Some(NumberingProperties { num_id, level })
    }
}

fn merge_numbering(
    direct: Option<NumberingProperties>,
    inherited: Option<NumberingProperties>,
) -> Option<(String, u8)> {
    let direct = direct.unwrap_or_default();
    let inherited = inherited.unwrap_or_default();
    let num_id = direct.num_id.or(inherited.num_id)?;
    if num_id == "0" {
        return None;
    }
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

struct McState {
    depth: usize,
    choice_taken: bool,
}

fn mc_choice_supported<R: BufRead>(reader: &XmlReader<R>, el: &StartElement) -> bool {
    let Some(requires) = el.attr_local("Requires") else {
        return true;
    };
    for prefix in requires.split_whitespace() {
        let uri = reader.resolve_prefix(prefix);
        let supported = matches!(
            uri,
            Some(W_NS | WP_NS | A_NS | PIC_NS | R_NS | WPS_NS | VML_NS | O_NS | MC_NS)
        );
        if !supported {
            return false;
        }
    }
    true
}

struct ActiveDrawing {
    slot: usize,
    depth: usize,
    pos_axis: Option<(u8, usize)>,
    in_pos_offset: Option<(u8, usize)>,
    sp_pr_depth: usize,
    ln_depth: usize,
    solid_fill_depth: usize,
    av_lst_depth: usize,
    effect_lst_depth: usize,
    color_depth: usize,
}

impl ActiveDrawing {
    fn new(slot: usize) -> Self {
        Self {
            slot,
            depth: 1,
            pos_axis: None,
            in_pos_offset: None,
            sp_pr_depth: 0,
            ln_depth: 0,
            solid_fill_depth: 0,
            av_lst_depth: 0,
            effect_lst_depth: 0,
            color_depth: 0,
        }
    }

    fn enter_element(&mut self, el: &StartElement, child_empty: bool) {
        if child_empty {
            return;
        }
        self.depth += 1;
        if let Some((_, depth)) = self.pos_axis.as_mut() {
            *depth += 1;
        }
        if let Some((_, depth)) = self.in_pos_offset.as_mut() {
            *depth += 1;
        }
        if self.sp_pr_depth > 0 {
            self.sp_pr_depth += 1;
        } else if el.name.local == "spPr" {
            self.sp_pr_depth = 1;
        }
        if self.ln_depth > 0 {
            self.ln_depth += 1;
        } else if self.sp_pr_depth > 0 && el.name.local == "ln" {
            self.ln_depth = 1;
        }
        if self.solid_fill_depth > 0 {
            self.solid_fill_depth += 1;
        } else if self.sp_pr_depth > 0 && el.name.local == "solidFill" {
            self.solid_fill_depth = 1;
        }
        if self.av_lst_depth > 0 {
            self.av_lst_depth += 1;
        } else if self.sp_pr_depth > 0 && el.name.local == "avLst" {
            self.av_lst_depth = 1;
        }
        if self.effect_lst_depth > 0 {
            self.effect_lst_depth += 1;
        } else if self.sp_pr_depth > 0 && el.name.local == "effectLst" {
            self.effect_lst_depth = 1;
        }
        if self.color_depth > 0 {
            self.color_depth += 1;
        } else if self.sp_pr_depth > 0
            && self.solid_fill_depth > 0
            && matches!(el.name.local.as_str(), "srgbClr" | "schemeClr")
        {
            self.color_depth = 1;
        }
    }

    fn leave_element(&mut self) -> bool {
        if let Some((_, depth)) = self.in_pos_offset.as_mut() {
            *depth = depth.saturating_sub(1);
            if *depth == 0 {
                self.in_pos_offset = None;
            }
        }
        if let Some((_, depth)) = self.pos_axis.as_mut() {
            *depth = depth.saturating_sub(1);
            if *depth == 0 {
                self.pos_axis = None;
            }
        }
        self.sp_pr_depth = self.sp_pr_depth.saturating_sub(1);
        self.ln_depth = self.ln_depth.saturating_sub(1);
        self.solid_fill_depth = self.solid_fill_depth.saturating_sub(1);
        self.av_lst_depth = self.av_lst_depth.saturating_sub(1);
        self.effect_lst_depth = self.effect_lst_depth.saturating_sub(1);
        self.color_depth = self.color_depth.saturating_sub(1);
        self.depth -= 1;
        self.depth > 0
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_textbox_content<R: BufRead>(
    reader: &mut XmlReader<R>,
    is_empty: bool,
    base_path: &str,
    source: &DocumentSource,
    styles: &ResolvedStyles,
    defaults: &ParagraphDefaults,
    numbering: &NumberingDefinitions,
    theme: &Theme,
    textbox_depth: usize,
    rounded_measures: &mut usize,
    insertions: &mut usize,
    deletions: &mut usize,
) -> Result<(Vec<Block>, Vec<Diagnostic>), DocsightError> {
    if textbox_depth > MAX_TEXTBOX_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "nested textbox depth".to_owned(),
            limit: MAX_TEXTBOX_DEPTH as u64,
        });
    }
    let mut blocks = Vec::new();
    let mut warnings = Vec::new();
    if is_empty {
        return Ok((blocks, warnings));
    }
    let mut para_index = 0_u32;
    let mut order = 0_u32;
    let mut depth = 1_usize;
    loop {
        let (el, child_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { .. } => {
                depth -= 1;
                if depth == 0 {
                    return Ok((blocks, warnings));
                }
                continue;
            }
            XmlEvent::Text(_) => continue,
            XmlEvent::Eof => {
                return Err(DocsightError::MalformedDocument {
                    message: "invalid OOXML: unclosed txbxContent element".to_owned(),
                });
            }
        };
        *rounded_measures += count_element_rounded_measures(&el);
        count_tracked_change(&el, insertions, deletions);
        if depth == 1 && el.has_name(W_NS, "p") {
            para_index += 1;
            let p_path = format!("{base_path}/txbx/p[{para_index}]");
            let streamed = stream_paragraph_with_depth(
                reader,
                child_empty,
                &p_path,
                source,
                styles,
                defaults,
                numbering,
                theme,
                &mut order,
                None,
                textbox_depth,
                rounded_measures,
                insertions,
                deletions,
            )?;
            let anchor_block = streamed.blocks.first().map(|block| block.id);
            if !streamed.drawings.is_empty() {
                warnings.push(Diagnostic {
                    code: "DOCX_SHAPE_VISUAL_OMITTED".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "nested DrawingML object inside textbox paragraph {p_path} is omitted"
                    ),
                    effect: "drawings nested inside a shape textbox are not projected into layout or render".to_owned(),
                    object: anchor_block,
                    page: None,
                    occurrences: None,
                });
            }
            if !streamed.note_anchors.is_empty() {
                warnings.push(Diagnostic {
                    code: "DOCX_BODY_ELEMENT_UNSUPPORTED".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "note or comment anchor inside textbox paragraph {p_path} is not projected"
                    ),
                    effect: "footnote, endnote, or comment anchors nested inside a shape textbox are not resolved".to_owned(),
                    object: anchor_block,
                    page: None,
                    occurrences: None,
                });
            }
            if !streamed.revisions.is_empty() {
                warnings.push(Diagnostic {
                    code: "DOCX_BODY_ELEMENT_UNSUPPORTED".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "tracked change revision record inside textbox paragraph {p_path} is not projected"
                    ),
                    effect: "tracked change counts include textbox edits, but per-revision records inside a textbox are not emitted".to_owned(),
                    object: anchor_block,
                    page: None,
                    occurrences: None,
                });
            }
            if !streamed.bookmarks.is_empty() {
                warnings.push(Diagnostic {
                    code: "DOCX_BODY_ELEMENT_UNSUPPORTED".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "bookmark inside textbox paragraph {p_path} is not projected"
                    ),
                    effect: "bookmarks nested inside a shape textbox are not projected into the document bookmark table".to_owned(),
                    object: anchor_block,
                    page: None,
                    occurrences: None,
                });
            }
            blocks.extend(streamed.blocks);
            warnings.extend(streamed.warnings);
            continue;
        }
        if depth == 1 {
            warnings.push(Diagnostic {
                code: "DOCX_BODY_ELEMENT_UNSUPPORTED".to_owned(),
                severity: DiagnosticSeverity::Warning,
                message: format!(
                    "unsupported element {} inside DrawingML textbox at {base_path}",
                    el.name.local
                ),
                effect: "non-paragraph elements inside a shape textbox are not projected into layout or render".to_owned(),
                object: None,
                page: None,
                occurrences: None,
            });
            if !child_empty {
                stream_unknown_children(reader, rounded_measures, insertions, deletions, None)?;
            }
            continue;
        }
        if !child_empty {
            depth += 1;
        }
    }
}

struct ActiveRevision {
    id: String,
    kind: TrackedChangeKind,
    author: Option<String>,
    date: Option<String>,
    text: String,
    depth: usize,
}

struct StreamedParagraph {
    blocks: Vec<Block>,
    warnings: Vec<Diagnostic>,
    section_spec: Option<SectionSpec>,
    bookmarks: Vec<(String, String)>,
    revisions: Vec<TrackedChangeRecord>,
    drawings: Vec<DrawingFacts>,
    note_anchors: Vec<(u8, String)>,
}

fn tracked_change_kind(el: &StartElement) -> Option<TrackedChangeKind> {
    if el.name.namespace.as_deref() != Some(W_NS) {
        return None;
    }
    match el.name.local.as_str() {
        "ins" => Some(TrackedChangeKind::Insert),
        "del" => Some(TrackedChangeKind::Delete),
        "moveFrom" => Some(TrackedChangeKind::MoveFrom),
        "moveTo" => Some(TrackedChangeKind::MoveTo),
        _ => None,
    }
}

fn complex_fields_suppress_text(fields: &[OpenField]) -> bool {
    suppresses_text(fields)
}

#[allow(clippy::too_many_arguments)]
fn stream_paragraph<R: BufRead>(
    reader: &mut XmlReader<R>,
    is_empty: bool,
    base_path: &str,
    source: &DocumentSource,
    styles: &ResolvedStyles,
    defaults: &ParagraphDefaults,
    numbering: &NumberingDefinitions,
    theme: &Theme,
    reading_order: &mut u32,
    body_ctx: Option<&mut BodyContext<'_>>,
    rounded_measures: &mut usize,
    insertions: &mut usize,
    deletions: &mut usize,
) -> Result<StreamedParagraph, DocsightError> {
    stream_paragraph_with_depth(
        reader,
        is_empty,
        base_path,
        source,
        styles,
        defaults,
        numbering,
        theme,
        reading_order,
        body_ctx,
        0,
        rounded_measures,
        insertions,
        deletions,
    )
}

#[allow(clippy::too_many_arguments)]
fn stream_paragraph_with_depth<R: BufRead>(
    reader: &mut XmlReader<R>,
    is_empty: bool,
    base_path: &str,
    source: &DocumentSource,
    styles: &ResolvedStyles,
    defaults: &ParagraphDefaults,
    numbering: &NumberingDefinitions,
    theme: &Theme,
    reading_order: &mut u32,
    mut body_ctx: Option<&mut BodyContext<'_>>,
    textbox_depth: usize,
    rounded_measures: &mut usize,
    insertions: &mut usize,
    deletions: &mut usize,
) -> Result<StreamedParagraph, DocsightError> {
    let mut props = ParagraphProps::default();
    let mut section_spec = None;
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
    let mut complex_fields: Vec<OpenField> = Vec::new();
    let mut complex_field_buffers: Vec<String> = Vec::new();
    let mut in_instr_depth = 0_usize;
    let mut in_del_text_depth = 0_usize;
    let mut revision_stack: Vec<ActiveRevision> = Vec::new();
    let mut finished_revisions: Vec<TrackedChangeRecord> = Vec::new();
    let mut para_bookmarks: Vec<(String, String)> = Vec::new();
    let mut para_note_anchors: Vec<(u8, String)> = Vec::new();
    let mut del_depth = 0_usize;
    let mut in_t_depth = 0_usize;
    let mut run_index = 0_usize;
    let mut field_index = 0_usize;
    let mut tag_stack: Vec<String> = Vec::new();
    let mut mc_stack: Vec<McState> = Vec::new();

    if !is_empty {
        loop {
            let (el, child_empty) = match reader.next_event()? {
                XmlEvent::Start(el) => (el, false),
                XmlEvent::Empty(el) => (el, true),
                XmlEvent::Text(chunk) => {
                    for drawing in &mut active_drawings {
                        if let Some((axis, _)) = drawing.in_pos_offset {
                            let slot = &mut drawings[drawing.slot];
                            let target = if axis == 0 {
                                &mut slot.offset_x_raw
                            } else {
                                &mut slot.offset_y_raw
                            };
                            target.get_or_insert_with(String::new).push_str(&chunk);
                        }
                    }
                    if in_instr_depth > 0 {
                        if let Some(field) = complex_fields.last_mut()
                            && field.phase == FieldPhase::Instruction
                        {
                            field.instruction.push_str(&chunk);
                        }
                        continue;
                    }
                    if in_del_text_depth > 0 {
                        if let Some(rev) = revision_stack.iter_mut().rev().find(|r| {
                            matches!(
                                r.kind,
                                TrackedChangeKind::Delete | TrackedChangeKind::MoveFrom
                            )
                        }) {
                            rev.text.push_str(&chunk);
                        }
                        continue;
                    }
                    if in_t_depth > 0 && del_depth == 0 {
                        let in_instruction = complex_fields
                            .iter()
                            .any(|field| field.phase == FieldPhase::Instruction);
                        let in_placeholder_result = complex_fields.iter().any(|field| {
                            field.phase == FieldPhase::Result && field.placeholder.is_some()
                        });
                        if !placeholder_fields.is_empty() || in_placeholder_result {
                        } else if in_instruction {
                            if let Some(buf) = complex_field_buffers.last_mut() {
                                buf.push_str(&chunk);
                            }
                        } else {
                            if active_run_depth == 2
                                && let Some(run) = active_run.as_mut()
                            {
                                run.text_buf.push_str(&chunk);
                            } else if let Some(seg) = run_segments.last_mut() {
                                seg.push(RawRun {
                                    text: chunk.clone(),
                                    r_style: None,
                                    direct_format: RunFormat::default(),
                                    source_suffix: format!("t[{}]", seg.len() + 1),
                                });
                            }
                            for (_, link) in &mut hyperlink_stack {
                                link.text.push_str(&chunk);
                            }
                            if let Some(rev) = revision_stack.iter_mut().rev().find(|r| {
                                matches!(
                                    r.kind,
                                    TrackedChangeKind::Insert | TrackedChangeKind::MoveTo
                                )
                            }) {
                                rev.text.push_str(&chunk);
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
                    if name.has_name(W_NS, "delText") && in_del_text_depth > 0 {
                        in_del_text_depth -= 1;
                    }
                    if name.has_name(W_NS, "instrText") && in_instr_depth > 0 {
                        in_instr_depth -= 1;
                    }
                    if (name.has_name(W_NS, "del") || name.has_name(W_NS, "moveFrom"))
                        && del_depth > 0
                    {
                        del_depth -= 1;
                    }
                    for rev in &mut revision_stack {
                        rev.depth = rev.depth.saturating_sub(1);
                    }
                    while revision_stack.last().is_some_and(|r| r.depth == 0) {
                        if let Some(rev) = revision_stack.pop() {
                            finished_revisions.push(TrackedChangeRecord {
                                id: rev.id,
                                kind: rev.kind,
                                author: rev.author,
                                date: rev.date,
                                text: rev.text,
                                block_id: None,
                            });
                        }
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
                    active_drawings.retain_mut(ActiveDrawing::leave_element);
                    mc_stack.retain_mut(|mc| {
                        mc.depth = mc.depth.saturating_sub(1);
                        mc.depth > 0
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
                    theme,
                    rounded_measures,
                )?;
                props = p_props;
                section_spec = sect;
                continue;
            }
            if el.has_name(W_NS, "sdtPr") || el.has_name(W_NS, "sdtEndPr") {
                if !child_empty {
                    skip_element(reader)?;
                }
                continue;
            }
            if el.has_name(W_NS, "bookmarkStart") {
                if let (Some(id), Some(name)) = (
                    el.attr_ns_or_local(W_NS, "id"),
                    el.attr_ns_or_local(W_NS, "name"),
                ) {
                    para_bookmarks.push((id.to_owned(), name.to_owned()));
                }
                if !child_empty {
                    skip_element(reader)?;
                }
                continue;
            }
            if el.has_name(W_NS, "bookmarkEnd") {
                if !child_empty {
                    skip_element(reader)?;
                }
                continue;
            }

            if depth_in_p == 0 {
                if !KNOWN_PARAGRAPH_CHILDREN.contains(&el.name.local.as_str()) {
                    unknown.insert(format!("p/{}", el.name.local));
                }
            } else if depth_in_p == 1
                && let Some(parent_name) = tag_stack.last()
                && RUN_CONTAINERS.contains(&parent_name.as_str())
                && !KNOWN_RUN_CHILDREN.contains(&el.name.local.as_str())
            {
                unknown.insert(format!("{parent_name}/{}", el.name.local));
            }
            if el.name.local == "oMath" {
                unknown.insert("oMath".to_owned());
            }

            let mut started_revision = false;
            if let Some(kind) = tracked_change_kind(&el) {
                let id = el.attr_ns_or_local(W_NS, "id").unwrap_or("").to_owned();
                let author = el.attr_ns_or_local(W_NS, "author").map(str::to_owned);
                let date = el.attr_ns_or_local(W_NS, "date").map(str::to_owned);
                if child_empty {
                    finished_revisions.push(TrackedChangeRecord {
                        id,
                        kind,
                        author,
                        date,
                        text: String::new(),
                        block_id: None,
                    });
                } else {
                    revision_stack.push(ActiveRevision {
                        id,
                        kind,
                        author,
                        date,
                        text: String::new(),
                        depth: 1,
                    });
                    started_revision = true;
                }
            }

            let mut started_mc = false;
            if el.has_name(MC_NS, "AlternateContent") {
                if !child_empty {
                    started_mc = true;
                }
            } else if el.has_name(MC_NS, "Choice")
                && let Some(state) = mc_stack.last_mut()
                && state.depth == 1
            {
                if !state.choice_taken && mc_choice_supported(reader, &el) {
                    state.choice_taken = true;
                } else {
                    if !child_empty {
                        skip_element(reader)?;
                    }
                    continue;
                }
            } else if el.has_name(MC_NS, "Fallback")
                && let Some(state) = mc_stack.last()
                && state.depth == 1
                && state.choice_taken
            {
                if !child_empty {
                    skip_element(reader)?;
                }
                continue;
            }
            if el.has_name(W_NS, "txbxContent") && !active_drawings.is_empty() {
                if let Some(active) = active_drawings.last() {
                    let slot_idx = active.slot;
                    drawings[slot_idx].has_txbx = true;
                    let (tb_blocks, tb_warnings) = stream_textbox_content(
                        reader,
                        child_empty,
                        base_path,
                        source,
                        styles,
                        defaults,
                        numbering,
                        theme,
                        textbox_depth + 1,
                        rounded_measures,
                        insertions,
                        deletions,
                    )?;
                    drawings[slot_idx].textbox_blocks.extend(tb_blocks);
                    drawings[slot_idx].textbox_warnings.extend(tb_warnings);
                } else if !child_empty {
                    skip_element(reader)?;
                }
                continue;
            }
            let mut started_drawing = false;
            let mut started_hyperlink = false;
            for active in &mut active_drawings {
                drawings[active.slot].observe(
                    &el,
                    active.sp_pr_depth > 0,
                    active.ln_depth > 0,
                    active.solid_fill_depth > 0,
                    active.av_lst_depth > 0,
                    active.effect_lst_depth > 0,
                    active.color_depth > 0,
                    theme,
                )?;
                if el.name.local == "positionH" && !child_empty {
                    active.pos_axis = Some((0, 0));
                } else if el.name.local == "positionV" && !child_empty {
                    active.pos_axis = Some((1, 0));
                } else if el.name.local == "posOffset"
                    && !child_empty
                    && let Some((axis, _)) = active.pos_axis
                {
                    active.in_pos_offset = Some((axis, 0));
                }
            }
            if el.has_name(W_NS, "drawing") || el.has_name(W_NS, "pict") {
                let mut facts = DrawingFacts::default();
                facts.observe(&el, false, false, false, false, false, false, theme)?;
                drawings.push(facts);
                if !child_empty {
                    started_drawing = true;
                }
            }
            if matches!(
                el.name.local.as_str(),
                "footnoteReference" | "endnoteReference" | "commentRangeStart"
            ) && let Some(id) = el.attr_ns_or_local(W_NS, "id")
                && id != "-1"
                && id != "0"
            {
                if let Some(ctx) = body_ctx.as_deref_mut() {
                    let target = match el.name.local.as_str() {
                        "commentRangeStart" => &mut ctx.comment_anchors,
                        "footnoteReference" => &mut ctx.footnote_anchors,
                        _ => &mut ctx.endnote_anchors,
                    };
                    target
                        .entry(id.to_owned())
                        .or_insert_with(|| base_path.to_owned());
                } else {
                    let kind = match el.name.local.as_str() {
                        "footnoteReference" => 0_u8,
                        "endnoteReference" => 1_u8,
                        _ => 2_u8,
                    };
                    para_note_anchors.push((kind, id.to_owned()));
                }
            }
            if let Some(ctx) = body_ctx.as_deref_mut()
                && el.has_name(W_NS, "hyperlink")
                && !child_empty
            {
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

            if !child_empty {
                for active in &mut active_drawings {
                    active.enter_element(&el, child_empty);
                }
            }
            if started_drawing {
                active_drawings.push(ActiveDrawing::new(drawings.len() - 1));
            }

            let is_del = el.has_name(W_NS, "del") || el.has_name(W_NS, "moveFrom");
            let is_placeholder_fld =
                el.name.local == "fldSimple" && simple_field_placeholder(&el).is_some();
            let mut started_run = false;
            let mut started_placeholder_fld = false;

            if el.has_name(W_NS, "delText") && !child_empty {
                in_del_text_depth += 1;
            } else if del_depth == 0 {
                if !placeholder_fields.is_empty() {
                    if let Some(field) = placeholder_fields.last_mut() {
                        if !field.captured_first_run && el.has_name(W_NS, "r") && !child_empty {
                            field.captured_first_run = true;
                            field.in_first_run = true;
                        } else if field.in_first_run && el.has_name(W_NS, "rPr") {
                            let (r_style, fmt) = stream_run_properties(
                                reader,
                                child_empty,
                                theme,
                                rounded_measures,
                            )?;
                            let raw_run = &mut run_segments[field.segment_index][field.slot_index];
                            raw_run.r_style = r_style;
                            raw_run.direct_format = fmt;
                            continue;
                        }
                    }
                } else if el.has_name(W_NS, "fldChar") {
                    match el.attr(W_NS, "fldCharType") {
                        Some("begin") => {
                            complex_fields.push(OpenField {
                                instruction: String::new(),
                                phase: FieldPhase::Instruction,
                                placeholder: None,
                            });
                            complex_field_buffers.push(String::new());
                        }
                        Some("separate") => {
                            if let Some(field) = complex_fields.last_mut()
                                && field.phase == FieldPhase::Instruction
                            {
                                if let Some(buf) = complex_field_buffers.last_mut() {
                                    buf.clear();
                                }
                                field.phase = FieldPhase::Result;
                                field.placeholder = field_placeholder(&field.instruction);
                                if let Some(placeholder) = field.placeholder {
                                    for (_, link) in &mut hyperlink_stack {
                                        link.text.push_str(placeholder);
                                    }
                                    if active_run_depth == 1
                                        && let Some(run) = active_run.as_mut()
                                    {
                                        run.text_buf.push_str(placeholder);
                                    } else {
                                        field_index += 1;
                                        let seg_idx = run_segments.len() - 1;
                                        run_segments[seg_idx].push(RawRun {
                                            text: placeholder.to_owned(),
                                            r_style: None,
                                            direct_format: RunFormat::default(),
                                            source_suffix: format!("fldChar[{field_index}]"),
                                        });
                                    }
                                }
                            }
                        }
                        Some("end") => {
                            let _ = complex_field_buffers.pop();
                            if let Some(field) = complex_fields.pop()
                                && field.phase == FieldPhase::Instruction
                                && let Some(placeholder) = field_placeholder(&field.instruction)
                            {
                                for (_, link) in &mut hyperlink_stack {
                                    link.text.push_str(placeholder);
                                }
                                if active_run_depth == 1
                                    && let Some(run) = active_run.as_mut()
                                {
                                    run.text_buf.push_str(placeholder);
                                } else {
                                    field_index += 1;
                                    let seg_idx = run_segments.len() - 1;
                                    run_segments[seg_idx].push(RawRun {
                                        text: placeholder.to_owned(),
                                        r_style: None,
                                        direct_format: RunFormat::default(),
                                        source_suffix: format!("fldChar[{field_index}]"),
                                    });
                                }
                            }
                        }
                        Some(other) => {
                            return Err(DocsightError::MalformedDocument {
                                message: format!(
                                    "body field character type {other} is not defined"
                                ),
                            });
                        }
                        None => {
                            return Err(DocsightError::MalformedDocument {
                                message: "body field character has no fldCharType".to_owned(),
                            });
                        }
                    }
                } else if el.has_name(W_NS, "instrText") {
                    if !child_empty {
                        in_instr_depth += 1;
                    }
                } else if is_placeholder_fld {
                    if let Some(placeholder) = simple_field_placeholder(&el) {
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
                        stream_run_properties(reader, child_empty, theme, rounded_measures)?;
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
                    if complex_fields
                        .iter()
                        .any(|field| field.phase == FieldPhase::Instruction)
                    {
                        if let Some(buf) = complex_field_buffers.last_mut() {
                            buf.push('\t');
                        }
                    } else if !complex_fields_suppress_text(&complex_fields) {
                        if active_run_depth == 1
                            && let Some(run) = active_run.as_mut()
                        {
                            run.text_buf.push('\t');
                        } else if let Some(seg) = run_segments.last_mut() {
                            seg.push(RawRun {
                                text: "\t".to_owned(),
                                r_style: None,
                                direct_format: RunFormat::default(),
                                source_suffix: format!("tab[{}]", seg.len() + 1),
                            });
                        }
                        for (_, link) in &mut hyperlink_stack {
                            link.text.push('\t');
                        }
                    }
                } else if el.has_name(W_NS, "noBreakHyphen") {
                    if complex_fields
                        .iter()
                        .any(|field| field.phase == FieldPhase::Instruction)
                    {
                        if let Some(buf) = complex_field_buffers.last_mut() {
                            buf.push('\u{2011}');
                        }
                    } else if !complex_fields_suppress_text(&complex_fields) {
                        if active_run_depth == 1
                            && let Some(run) = active_run.as_mut()
                        {
                            run.text_buf.push('\u{2011}');
                        } else if let Some(seg) = run_segments.last_mut() {
                            seg.push(RawRun {
                                text: "\u{2011}".to_owned(),
                                r_style: None,
                                direct_format: RunFormat::default(),
                                source_suffix: format!("nbh[{}]", seg.len() + 1),
                            });
                        }
                        for (_, link) in &mut hyperlink_stack {
                            link.text.push('\u{2011}');
                        }
                    }
                } else if el.has_name(W_NS, "softHyphen") {
                    if complex_fields
                        .iter()
                        .any(|field| field.phase == FieldPhase::Instruction)
                    {
                        if let Some(buf) = complex_field_buffers.last_mut() {
                            buf.push('\u{00AD}');
                        }
                    } else if !complex_fields_suppress_text(&complex_fields) {
                        if active_run_depth == 1
                            && let Some(run) = active_run.as_mut()
                        {
                            run.text_buf.push('\u{00AD}');
                        } else if let Some(seg) = run_segments.last_mut() {
                            seg.push(RawRun {
                                text: "\u{00AD}".to_owned(),
                                r_style: None,
                                direct_format: RunFormat::default(),
                                source_suffix: format!("shy[{}]", seg.len() + 1),
                            });
                        }
                        for (_, link) in &mut hyperlink_stack {
                            link.text.push('\u{00AD}');
                        }
                    }
                } else if el.has_name(W_NS, "br") || el.has_name(W_NS, "cr") {
                    if is_page_break_element(&el) {
                        if active_run_depth == 1
                            && let Some(run) = active_run.as_mut()
                            && !run.text_buf.is_empty()
                            && let Some(seg) = run_segments.last_mut()
                        {
                            seg.push(RawRun {
                                text: std::mem::take(&mut run.text_buf),
                                r_style: run.r_style.clone(),
                                direct_format: run.direct_format.clone(),
                                source_suffix: format!("r[{}]", run.run_index),
                            });
                        }
                        let first_segment_empty = run_segments.len() == 1
                            && run_segments[0].iter().all(|r| r.text.trim().is_empty());
                        if first_segment_empty {
                            leading_page_break = true;
                        } else {
                            run_segments.push(Vec::new());
                        }
                    } else if complex_fields
                        .iter()
                        .any(|field| field.phase == FieldPhase::Instruction)
                    {
                        if let Some(buf) = complex_field_buffers.last_mut() {
                            buf.push('\n');
                        }
                    } else if !complex_fields_suppress_text(&complex_fields) {
                        if active_run_depth == 1
                            && let Some(run) = active_run.as_mut()
                        {
                            run.text_buf.push('\n');
                        } else if let Some(seg) = run_segments.last_mut() {
                            seg.push(RawRun {
                                text: "\n".to_owned(),
                                r_style: None,
                                direct_format: RunFormat::default(),
                                source_suffix: format!("br[{}]", seg.len() + 1),
                            });
                        }
                        for (_, link) in &mut hyperlink_stack {
                            link.text.push('\n');
                        }
                    }
                }
            } else {
                let del_chunk = if el.has_name(W_NS, "tab") {
                    Some("\t")
                } else if el.has_name(W_NS, "noBreakHyphen") {
                    Some("\u{2011}")
                } else if el.has_name(W_NS, "softHyphen") {
                    Some("\u{00AD}")
                } else if (el.has_name(W_NS, "br") || el.has_name(W_NS, "cr"))
                    && !is_page_break_element(&el)
                {
                    Some("\n")
                } else {
                    None
                };
                if let Some(ch) = del_chunk
                    && let Some(rev) = revision_stack.iter_mut().rev().find(|r| {
                        matches!(
                            r.kind,
                            TrackedChangeKind::Delete | TrackedChangeKind::MoveFrom
                        )
                    })
                {
                    rev.text.push_str(ch);
                }
            }

            if el.has_name(W_NS, "rPr") && del_depth > 0 {
                let _ = stream_run_properties(reader, child_empty, theme, rounded_measures)?;
                continue;
            }
            if !child_empty {
                if !revision_stack.is_empty() {
                    let skip = usize::from(started_revision);
                    let len = revision_stack.len();
                    for rev in &mut revision_stack[..len - skip] {
                        rev.depth += 1;
                    }
                }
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
                for mc in &mut mc_stack {
                    mc.depth += 1;
                }
                if started_mc {
                    mc_stack.push(McState {
                        depth: 1,
                        choice_taken: false,
                    });
                }
                tag_stack.push(el.name.local);
            }
        }
    }

    if let Some(ctx) = body_ctx.as_deref_mut() {
        let doc_prefix = format!("/{}", ctx.document_path);
        for (target, text) in hyperlink_slots.into_iter().flatten() {
            ctx.link_counter += 1;
            let source_path = format!("{doc_prefix}::link[{}]", ctx.link_counter);
            ctx.links.push(Hyperlink {
                id: ctx.source.object_id("lnk", &source_path)?,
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

    let unclosed_field = !complex_fields.is_empty();
    if unclosed_field {
        for buf in complex_field_buffers {
            if !buf.is_empty() {
                field_index += 1;
                if let Some(seg) = run_segments.last_mut() {
                    seg.push(RawRun {
                        text: buf,
                        r_style: None,
                        direct_format: RunFormat::default(),
                        source_suffix: format!("fldChar[{field_index}]"),
                    });
                }
            }
        }
    }

    let mut trailing_page_break = false;
    if run_segments.len() > 1
        && run_segments
            .last()
            .is_some_and(|segment| segment.iter().all(|run| run.text.trim().is_empty()))
    {
        run_segments.pop();
        trailing_page_break = true;
    }

    let style_id = props.style_id;
    let effective_style_id = style_id.as_deref().or(defaults.style_id.as_deref());
    let mut block_format = defaults.paragraph_format.clone();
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
    let inherited_numbering = resolve_style_numbering(style_id.as_deref(), styles, numbering);
    let list_reference = merge_numbering(props.numbering, inherited_numbering);
    let mut local_warnings = Vec::new();
    let list = resolve_list_marker(list_reference, numbering, &mut local_warnings);
    if let Some(list) = &list
        && let Some(level) = numbering
            .levels
            .get(&(list.numbering_id.clone(), list.level))
    {
        let mut format = level.paragraph_format.clone();
        merge_paragraph_format(&mut format, &block_format);
        block_format = format;
    }

    let unsupported: Vec<String> = unknown.into_iter().collect();
    let segment_count = run_segments.len();
    let last_segment = segment_count.saturating_sub(1);
    let mut blocks = Vec::with_capacity(segment_count);

    for (segment_index, raw_runs) in run_segments.into_iter().enumerate() {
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

        let text = if raw_runs.len() == 1 {
            raw_runs[0].text.clone()
        } else {
            let total_len = raw_runs.iter().map(|r| r.text.len()).sum();
            let mut combined = String::with_capacity(total_len);
            for raw in &raw_runs {
                combined.push_str(&raw.text);
            }
            combined
        };

        let inline_runs = raw_runs
            .into_iter()
            .map(|raw| {
                let mut format = base_run_format.clone();
                if let Some(r_style) = raw.r_style.as_deref()
                    && let Some(resolved) = styles.get(r_style)
                {
                    merge_run_format(&mut format, &resolved.run_format);
                }
                merge_run_format(&mut format, &raw.direct_format);
                InlineRun {
                    text: raw.text,
                    format,
                    source: SourceSpan::new(format!("{base_path}/{}", raw.source_suffix)),
                }
            })
            .collect::<Vec<_>>();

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

        let id = source.object_id(prefix, &source_path)?;
        if segment_index == 0 {
            warn_unsupported_run_content(&unsupported, &id, &mut local_warnings);
            if unclosed_field {
                local_warnings.push(Diagnostic {
                    code: "DOCX_COMPLEX_FIELD_UNCLOSED".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "paragraph {id} contains a complex field without a closing end character"
                    ),
                    effect: "buffered instruction-phase text was preserved as paragraph content"
                        .to_owned(),
                    object: Some(id),
                    page: None,
                    occurrences: None,
                });
            }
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
            format: block_format.clone(),
            continuations: Vec::new(),
            inline_runs,
            content,
        });
    }

    let mut out_bookmarks = Vec::new();
    let mut out_revisions = Vec::new();
    let mut out_drawings = Vec::new();
    let mut out_note_anchors = Vec::new();
    if let Some(ctx) = body_ctx {
        let first_id = blocks.first().map(|block| block.id);
        for (bm_id, bm_name) in para_bookmarks {
            ctx.bookmarks.push(Bookmark {
                id: bm_id,
                name: bm_name,
                block_id: first_id,
                page: None,
            });
        }
        for mut record in finished_revisions {
            record.block_id = first_id;
            ctx.tracked_records.push(record);
        }
        if !drawings.is_empty() {
            let figures = finalize_figures(drawings, ctx, reading_order)?;
            blocks.extend(figures);
        }
    } else {
        out_bookmarks = para_bookmarks;
        out_revisions = finished_revisions;
        out_drawings = drawings;
        out_note_anchors = para_note_anchors;
    }

    Ok(StreamedParagraph {
        blocks,
        warnings: local_warnings,
        section_spec,
        bookmarks: out_bookmarks,
        revisions: out_revisions,
        drawings: out_drawings,
        note_anchors: out_note_anchors,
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
            object: Some(*block_id),
            page: None,
            occurrences: None,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_table_at<R: BufRead>(
    reader: &mut XmlReader<R>,
    is_empty: bool,
    source_path: String,
    source: &DocumentSource,
    depth: usize,
    context: &TableContext<'_>,
    mut header_state: Option<&mut HeaderFieldState>,
    mut table_notes: Option<&mut TableBodyOut<'_>>,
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
    let mut column_widths_pt: Option<Vec<f32>> = None;
    let mut row_direct_props: Vec<TableRowStylePatch> = Vec::new();
    let mut table_patch = CellFormatPatch::default();
    let mut table_style_id: Option<String> = None;
    let mut table_look = TableLook::default();

    if !is_empty {
        let mut row_offset = 0_usize;
        let mut tbl_sdt_stack: Vec<usize> = Vec::new();
        let mut tbl_custom_xml_stack: Vec<usize> = Vec::new();
        loop {
            let (el, child_empty) = match reader.next_event()? {
                XmlEvent::Start(el) => (el, false),
                XmlEvent::Empty(el) => (el, true),
                XmlEvent::End { name, .. } => {
                    if name.has_name(W_NS, "customXml") && !tbl_custom_xml_stack.is_empty() {
                        tbl_custom_xml_stack.pop();
                        continue;
                    }
                    if let Some(d) = tbl_sdt_stack.last_mut() {
                        if *d == 0 {
                            tbl_sdt_stack.pop();
                        } else {
                            *d -= 1;
                        }
                        continue;
                    }
                    break;
                }
                XmlEvent::Text(_) => continue,
                XmlEvent::Eof => {
                    return Err(DocsightError::MalformedDocument {
                        message: "invalid OOXML: unclosed tbl element".to_owned(),
                    });
                }
            };
            *rounded_measures += count_element_rounded_measures(&el);
            count_tracked_change(&el, insertions, deletions);
            if let Some(out) = table_notes.as_deref_mut() {
                record_outside_tracked_change(&el, out.revisions);
            }
            if el.has_name(W_NS, "customXml") {
                if !child_empty {
                    tbl_custom_xml_stack.push(0);
                }
                continue;
            }
            if el.has_name(W_NS, "customXmlPr") && !tbl_custom_xml_stack.is_empty() {
                if !child_empty {
                    skip_element(reader)?;
                }
                continue;
            }
            if el.has_name(W_NS, "sdt") {
                if !child_empty {
                    tbl_sdt_stack.push(0);
                }
                continue;
            }
            if el.has_name(W_NS, "sdtContent") && !tbl_sdt_stack.is_empty() {
                if !child_empty && let Some(d) = tbl_sdt_stack.last_mut() {
                    *d += 1;
                }
                continue;
            }
            if (el.has_name(W_NS, "sdtPr") || el.has_name(W_NS, "sdtEndPr"))
                && !tbl_sdt_stack.is_empty()
            {
                if !child_empty {
                    skip_element(reader)?;
                }
                continue;
            }

            if el.has_name(W_NS, "tblPr") {
                let table_props =
                    stream_cell_format_patch(reader, child_empty, context.theme, rounded_measures)?;
                table_patch = table_props.patch;
                table_style_id = table_props.tbl_style;
                if let Some(look) = table_props.tbl_look {
                    table_look = look;
                }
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
                let mut row_direct = TableRowStylePatch::default();
                if !child_empty {
                    let mut tr_sdt_stack: Vec<usize> = Vec::new();
                    let mut tr_custom_xml_stack: Vec<usize> = Vec::new();
                    loop {
                        let (row_el, row_el_empty) = match reader.next_event()? {
                            XmlEvent::Start(el) => (el, false),
                            XmlEvent::Empty(el) => (el, true),
                            XmlEvent::End { name, .. } => {
                                if name.has_name(W_NS, "customXml")
                                    && !tr_custom_xml_stack.is_empty()
                                {
                                    tr_custom_xml_stack.pop();
                                    continue;
                                }
                                if let Some(d) = tr_sdt_stack.last_mut() {
                                    if *d == 0 {
                                        tr_sdt_stack.pop();
                                    } else {
                                        *d -= 1;
                                    }
                                    continue;
                                }
                                break;
                            }
                            XmlEvent::Text(_) => continue,
                            XmlEvent::Eof => {
                                return Err(DocsightError::MalformedDocument {
                                    message: "invalid OOXML: unclosed tr element".to_owned(),
                                });
                            }
                        };
                        *rounded_measures += count_element_rounded_measures(&row_el);
                        count_tracked_change(&row_el, insertions, deletions);
                        if let Some(out) = table_notes.as_deref_mut() {
                            record_outside_tracked_change(&row_el, out.revisions);
                        }
                        if row_el.has_name(W_NS, "customXml") {
                            if !row_el_empty {
                                tr_custom_xml_stack.push(0);
                            }
                            continue;
                        }
                        if row_el.has_name(W_NS, "customXmlPr") && !tr_custom_xml_stack.is_empty() {
                            if !row_el_empty {
                                skip_element(reader)?;
                            }
                            continue;
                        }
                        if row_el.has_name(W_NS, "sdt") {
                            if !row_el_empty {
                                tr_sdt_stack.push(0);
                            }
                            continue;
                        }
                        if row_el.has_name(W_NS, "sdtContent") && !tr_sdt_stack.is_empty() {
                            if !row_el_empty && let Some(d) = tr_sdt_stack.last_mut() {
                                *d += 1;
                            }
                            continue;
                        }
                        if (row_el.has_name(W_NS, "sdtPr") || row_el.has_name(W_NS, "sdtEndPr"))
                            && !tr_sdt_stack.is_empty()
                        {
                            if !row_el_empty {
                                skip_element(reader)?;
                            }
                            continue;
                        }
                        if row_el.has_name(W_NS, "trPr") {
                            let tr_props = stream_cell_format_patch(
                                reader,
                                row_el_empty,
                                context.theme,
                                rounded_measures,
                            )?;
                            row_direct.merge(TableRowStylePatch {
                                is_header: tr_props.is_header,
                                cant_split: tr_props.cant_split,
                                row_height: tr_props.row_height,
                            });
                        } else if row_el.has_name(W_NS, "tc") {
                            let mut cell_patch = CellFormatPatch::default();
                            let mut column_span = 1_u32;
                            let mut merge: Option<String> = None;
                            let mut cell_blocks = Vec::new();
                            let mut paragraph_index = 0_u32;
                            let mut nested_table_index = 0_u32;
                            let mut order = 0_u32;
                            let mut tc_sdt_stack: Vec<usize> = Vec::new();
                            let mut tc_custom_xml_stack: Vec<usize> = Vec::new();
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
                                        XmlEvent::End { name, .. } => {
                                            if name.has_name(W_NS, "customXml")
                                                && !tc_custom_xml_stack.is_empty()
                                            {
                                                tc_custom_xml_stack.pop();
                                                continue;
                                            }
                                            if let Some(d) = tc_sdt_stack.last_mut() {
                                                if *d == 0 {
                                                    tc_sdt_stack.pop();
                                                } else {
                                                    *d -= 1;
                                                }
                                                continue;
                                            }
                                            break;
                                        }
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
                                    if let Some(out) = table_notes.as_deref_mut() {
                                        record_outside_tracked_change(&tc_el, out.revisions);
                                    }
                                    if tc_el.has_name(W_NS, "customXml") {
                                        if !tc_el_empty {
                                            tc_custom_xml_stack.push(0);
                                        }
                                        continue;
                                    }
                                    if tc_el.has_name(W_NS, "customXmlPr")
                                        && !tc_custom_xml_stack.is_empty()
                                    {
                                        if !tc_el_empty {
                                            skip_element(reader)?;
                                        }
                                        continue;
                                    }
                                    if tc_el.has_name(W_NS, "sdt") {
                                        if !tc_el_empty {
                                            tc_sdt_stack.push(0);
                                        }
                                        continue;
                                    }
                                    if tc_el.has_name(W_NS, "sdtContent")
                                        && !tc_sdt_stack.is_empty()
                                    {
                                        if !tc_el_empty && let Some(d) = tc_sdt_stack.last_mut() {
                                            *d += 1;
                                        }
                                        continue;
                                    }
                                    if (tc_el.has_name(W_NS, "sdtPr")
                                        || tc_el.has_name(W_NS, "sdtEndPr"))
                                        && !tc_sdt_stack.is_empty()
                                    {
                                        if !tc_el_empty {
                                            skip_element(reader)?;
                                        }
                                        continue;
                                    }
                                    if tc_el.has_name(W_NS, "tcPr") {
                                        let tc_props = stream_cell_format_patch(
                                            reader,
                                            tc_el_empty,
                                            context.theme,
                                            rounded_measures,
                                        )?;
                                        cell_patch = tc_props.patch;
                                        if let Some(is_header) = tc_props.is_header {
                                            row_direct.is_header = Some(is_header);
                                        }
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
                                            table_notes.as_deref_mut(),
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
                                        let (
                                            mut parsed,
                                            p_warnings,
                                            cell_bookmarks,
                                            cell_revisions,
                                            cell_drawings,
                                            cell_note_anchors,
                                        ) = if let Some(hstate) = header_state.as_deref_mut() {
                                            let empty_rels = BTreeMap::new();
                                            let mut dummy_res = Vec::new();
                                            let mut dummy_links = Vec::new();
                                            order += 1;
                                            (
                                                vec![stream_header_paragraph(
                                                    reader,
                                                    tc_el_empty,
                                                    path.clone(),
                                                    "",
                                                    &empty_rels,
                                                    order,
                                                    source,
                                                    context.styles,
                                                    context.defaults,
                                                    context.theme,
                                                    MediaPolicy::Skip,
                                                    &BTreeSet::new(),
                                                    &BTreeMap::new(),
                                                    &BTreeMap::new(),
                                                    &mut dummy_res,
                                                    &mut dummy_links,
                                                    warnings,
                                                    hstate,
                                                    rounded_measures,
                                                )?],
                                                Vec::new(),
                                                Vec::new(),
                                                Vec::new(),
                                                Vec::new(),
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
                                                context.theme,
                                                &mut order,
                                                None,
                                                rounded_measures,
                                                insertions,
                                                deletions,
                                            )?;
                                            (
                                                streamed.blocks,
                                                streamed.warnings,
                                                streamed.bookmarks,
                                                streamed.revisions,
                                                streamed.drawings,
                                                streamed.note_anchors,
                                            )
                                        };
                                        let mut id_map = BTreeMap::new();
                                        for (segment, block) in parsed.iter_mut().enumerate() {
                                            let original_id = block.id;
                                            let path = if segment == 0 {
                                                path.clone()
                                            } else {
                                                format!("{path}::part[{}]", segment + 1)
                                            };
                                            block.source = SourceSpan::new(path.clone());
                                            let rewritten_id = source.object_id("p", &path)?;
                                            block.id = rewritten_id;
                                            id_map.insert(original_id, rewritten_id);
                                            for run in &mut block.inline_runs {
                                                run.source = block.source.clone();
                                            }
                                        }
                                        if let Some(out) = table_notes.as_deref_mut() {
                                            let anchor_path = parsed
                                                .first()
                                                .map(|block| block.source.path.clone())
                                                .unwrap_or_else(|| path.clone());
                                            for (kind, id) in cell_note_anchors {
                                                let target = match kind {
                                                    0 => &mut *out.footnote_anchors,
                                                    1 => &mut *out.endnote_anchors,
                                                    _ => &mut *out.comment_anchors,
                                                };
                                                target
                                                    .entry(id)
                                                    .or_insert_with(|| anchor_path.clone());
                                            }
                                            let first_id = parsed.first().map(|block| block.id);
                                            for (bm_id, bm_name) in cell_bookmarks {
                                                out.bookmarks.push(Bookmark {
                                                    id: bm_id,
                                                    name: bm_name,
                                                    block_id: first_id,
                                                    page: None,
                                                });
                                            }
                                            for mut record in cell_revisions {
                                                record.block_id = first_id;
                                                out.revisions.push(record);
                                            }
                                            if !cell_drawings.is_empty()
                                                && let Some(dctx) = &context.drawing_ctx
                                            {
                                                let mut dummy_links = Vec::new();
                                                let mut dummy_fn = BTreeMap::new();
                                                let mut dummy_en = BTreeMap::new();
                                                let mut dummy_cm = BTreeMap::new();
                                                let mut temp_ctx = BodyContext {
                                                    source,
                                                    document_path: dctx.document_path,
                                                    doc_dir: dctx.doc_dir,
                                                    rels: dctx.rels,
                                                    media_policy: dctx.media_policy,
                                                    media_paths: dctx.media_paths,
                                                    binary_part_digests: dctx.binary_part_digests,
                                                    binary_part_formats: dctx.binary_part_formats,
                                                    resources: out.resources,
                                                    links: &mut dummy_links,
                                                    link_counter: 0,
                                                    figure_index: *out.figure_index,
                                                    footnote_anchors: std::mem::take(&mut dummy_fn),
                                                    endnote_anchors: std::mem::take(&mut dummy_en),
                                                    comment_anchors: std::mem::take(&mut dummy_cm),
                                                    bookmarks: Vec::new(),
                                                    pending_bookmarks: Vec::new(),
                                                    tracked_records: Vec::new(),
                                                    warnings,
                                                };
                                                let figures = finalize_figures(
                                                    cell_drawings,
                                                    &mut temp_ctx,
                                                    &mut order,
                                                )?;
                                                *out.figure_index = temp_ctx.figure_index;
                                                parsed.extend(figures);
                                            }
                                        }
                                        for mut warning in p_warnings {
                                            if let Some(object) = warning.object.take() {
                                                warning.object = Some(
                                                    id_map.get(&object).copied().unwrap_or(object),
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
                                            table_notes
                                                .as_deref_mut()
                                                .map(|out| &mut *out.revisions),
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
                                        id: source.object_id("cell", &cell_source)?,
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
                                table_notes.as_deref_mut().map(|out| &mut *out.revisions),
                            )?;
                        }
                    }
                }
                row_direct_props.push(row_direct);
                columns = columns.max(column);
                active_merges = next_merges;
            } else if !child_empty {
                let _ = stream_unknown_children(
                    reader,
                    rounded_measures,
                    insertions,
                    deletions,
                    table_notes.as_deref_mut().map(|out| &mut *out.revisions),
                )?;
            }
        }
    }

    let resolved_style = table_style_id
        .as_deref()
        .and_then(|id| context.styles.get(id));
    let mut header_rows = 0_u32;
    let mut seen_non_header_row = false;
    let mut cant_split_rows = Vec::new();
    let mut row_heights_pt = Vec::with_capacity(row_direct_props.len());
    for (row_index, direct) in row_direct_props.into_iter().enumerate() {
        let row = u32::try_from(row_index).map_err(|_| table_size_error())?;
        let mut effective = TableRowStylePatch::default();
        if let Some(style) = resolved_style {
            effective.merge(style.tr_patch);
            let is_first_row = table_look.first_row && row == 0;
            let is_last_row = table_look.last_row && rows > 0 && row + 1 >= rows;
            if table_look.h_band && !is_first_row && !is_last_row {
                let data_row = row.saturating_sub(u32::from(table_look.first_row));
                let band_key = if data_row.is_multiple_of(2) {
                    "band1Horz"
                } else {
                    "band2Horz"
                };
                if let Some(patch) = style.tbl_style_tr_prs.get(band_key) {
                    effective.merge(*patch);
                }
            }
            if is_first_row && let Some(patch) = style.tbl_style_tr_prs.get("firstRow") {
                effective.merge(*patch);
            }
            if is_last_row && let Some(patch) = style.tbl_style_tr_prs.get("lastRow") {
                effective.merge(*patch);
            }
        }
        effective.merge(direct);
        if !seen_non_header_row && effective.is_header == Some(true) {
            header_rows = header_rows.checked_add(1).ok_or_else(table_size_error)?;
        } else {
            seen_non_header_row = true;
        }
        if effective.cant_split == Some(true) {
            cant_split_rows.push(row);
        }
        row_heights_pt.push(effective.row_height);
    }
    let style_patches = resolved_style
        .map(|s| s.cell_format_chain.as_slice())
        .unwrap_or(&[]);
    let cond_patches = resolved_style.map(|s| &s.tbl_style_prs);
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
        if let Some(conds) = cond_patches {
            let is_first_row = table_look.first_row && cell.row == 0;
            let is_last_row = table_look.last_row && rows > 0 && cell.row + cell.row_span >= rows;
            let is_first_col = table_look.first_col && cell.column == 0;
            let is_last_col =
                table_look.last_col && columns > 0 && cell.column + cell.column_span >= columns;
            if table_look.h_band && !is_first_row && !is_last_row {
                let data_row = cell.row.saturating_sub(u32::from(table_look.first_row));
                let band_key = if data_row.is_multiple_of(2) {
                    "band1Horz"
                } else {
                    "band2Horz"
                };
                if let Some(p) = conds.get(band_key) {
                    apply_cell_patch(
                        &mut cell.format,
                        p,
                        cell.row,
                        cell.column,
                        cell.row_span,
                        cell.column_span,
                        rows,
                        columns,
                    );
                }
            }
            if table_look.v_band && !is_first_col && !is_last_col {
                let data_col = cell.column.saturating_sub(u32::from(table_look.first_col));
                let band_key = if data_col.is_multiple_of(2) {
                    "band1Vert"
                } else {
                    "band2Vert"
                };
                if let Some(p) = conds.get(band_key) {
                    apply_cell_patch(
                        &mut cell.format,
                        p,
                        cell.row,
                        cell.column,
                        cell.row_span,
                        cell.column_span,
                        rows,
                        columns,
                    );
                }
            }
            for (active, key) in [
                (is_first_row, "firstRow"),
                (is_last_row, "lastRow"),
                (is_first_col, "firstCol"),
                (is_last_col, "lastCol"),
                (is_first_row && is_first_col, "nwCell"),
                (is_first_row && is_last_col, "neCell"),
                (is_last_row && is_first_col, "swCell"),
                (is_last_row && is_last_col, "seCell"),
            ] {
                if active && let Some(p) = conds.get(key) {
                    apply_cell_patch(
                        &mut cell.format,
                        p,
                        cell.row,
                        cell.column,
                        cell.row_span,
                        cell.column_span,
                        rows,
                        columns,
                    );
                }
            }
        }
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

    if row_heights_pt.iter().all(Option::is_none) {
        row_heights_pt.clear();
    }

    let id = source.object_id("tbl", &source_path)?;
    let span = SourceSpan::new(source_path);
    Ok((
        id,
        TableBlock {
            rows,
            columns,
            header_rows,
            cells,
            column_widths_pt,
            row_heights_pt,
            cant_split_rows,
            detector: None,
        },
        span,
    ))
}

fn stream_table_grid_widths<R: BufRead>(
    reader: &mut XmlReader<R>,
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

#[allow(clippy::too_many_arguments)]
fn parse_header_footer_once<R: BufRead>(
    reader: &mut XmlReader<R>,
    part: &str,
    owner_dir: &str,
    rels: &BTreeMap<String, (String, String)>,
    source: &DocumentSource,
    styles: &ResolvedStyles,
    defaults: &ParagraphDefaults,
    theme: &Theme,
    media_policy: MediaPolicy,
    media_paths: &BTreeSet<String>,
    binary_part_digests: &BTreeMap<String, String>,
    binary_part_formats: &BTreeMap<String, String>,
    resources: &mut Vec<Resource>,
    links: &mut Vec<Hyperlink>,
    warnings: &mut Vec<Diagnostic>,
) -> Result<ParsedHeaderFooter, DocsightError> {
    let mut hstate = HeaderFieldState {
        fields: Vec::new(),
        cached_fields: BTreeSet::new(),
        paragraph_texts: Vec::new(),
        floating_figures: Vec::new(),
        figure_index: 0,
        watermarks: Vec::new(),
    };
    let numbering = NumberingDefinitions::default();
    let table_ctx = TableContext {
        styles,
        defaults,
        numbering: &numbering,
        theme,
        drawing_ctx: None,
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
            reader,
            part,
            owner_dir,
            rels,
            source,
            &table_ctx,
            media_policy,
            media_paths,
            binary_part_digests,
            binary_part_formats,
            resources,
            links,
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
    blocks.append(&mut hstate.floating_figures);

    Ok(ParsedHeaderFooter {
        text: hstate.paragraph_texts.join("\n"),
        cached_fields: hstate.cached_fields,
        blocks,
        watermarks: hstate.watermarks,
    })
}

#[derive(Default)]
struct VmlWatermarkCandidate {
    text: Option<String>,
    width_pt: Option<f32>,
    height_pt: Option<f32>,
    rotation_deg: Option<f32>,
}

struct ActiveVmlWatermark {
    slot: usize,
    depth: usize,
}

#[derive(Default)]
struct DmlWatermarkCandidate {
    behind_doc: bool,
    width_pt: Option<f32>,
    height_pt: Option<f32>,
    rotation_deg: Option<f32>,
    label_hint: Option<String>,
    explicit: bool,
    text: String,
}

struct ActiveDmlWatermark {
    slot: usize,
    depth: usize,
    in_a_t: Option<usize>,
}

fn is_vml_watermark_identifier(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains("powerpluswatermarkobject") || lower.contains("wordpicturewatermark")
}

fn parse_vml_css_dimension_pt(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (number, factor) = if let Some(v) = trimmed.strip_suffix("pt") {
        (v.trim(), 1.0_f32)
    } else if let Some(v) = trimmed.strip_suffix("in") {
        (v.trim(), 72.0_f32)
    } else if let Some(v) = trimmed.strip_suffix("cm") {
        (v.trim(), 72.0_f32 / 2.54_f32)
    } else if let Some(v) = trimmed.strip_suffix("mm") {
        (v.trim(), 72.0_f32 / 25.4_f32)
    } else if let Some(v) = trimmed.strip_suffix("px") {
        (v.trim(), 72.0_f32 / 96.0_f32)
    } else {
        (trimmed, 1.0_f32)
    };
    let parsed = number.parse::<f32>().ok()?;
    let pt = parsed * factor;
    (pt.is_finite() && pt > 0.0).then_some(pt)
}

fn parse_vml_style_metrics(style: &str) -> (Option<f32>, Option<f32>, Option<f32>) {
    let mut width_pt = None;
    let mut height_pt = None;
    let mut rotation_deg = None;
    for part in style.split(';') {
        let Some((key, value)) = part.split_once(':') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "width" => width_pt = parse_vml_css_dimension_pt(value),
            "height" => height_pt = parse_vml_css_dimension_pt(value),
            "rotation" => {
                if let Ok(deg) = value.trim().parse::<f32>()
                    && deg.is_finite()
                {
                    rotation_deg = Some(deg);
                }
            }
            _ => {}
        }
    }
    (width_pt, height_pt, rotation_deg)
}

fn is_diagonal_rotation_deg(deg: f32) -> bool {
    if !deg.is_finite() {
        return false;
    }
    let normalized = deg.rem_euclid(180.0);
    let acute = normalized.min(180.0 - normalized);
    (15.0..=75.0).contains(&acute)
}

#[allow(clippy::too_many_arguments)]
fn stream_header_container<R: BufRead>(
    reader: &mut XmlReader<R>,
    part: &str,
    owner_dir: &str,
    rels: &BTreeMap<String, (String, String)>,
    source: &DocumentSource,
    table_ctx: &TableContext<'_>,
    media_policy: MediaPolicy,
    media_paths: &BTreeSet<String>,
    binary_part_digests: &BTreeMap<String, String>,
    binary_part_formats: &BTreeMap<String, String>,
    resources: &mut Vec<Resource>,
    links: &mut Vec<Hyperlink>,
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
                    owner_dir,
                    rels,
                    source,
                    table_ctx,
                    media_policy,
                    media_paths,
                    binary_part_digests,
                    binary_part_formats,
                    resources,
                    links,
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
                owner_dir,
                rels,
                order,
                source,
                table_ctx.styles,
                table_ctx.defaults,
                table_ctx.theme,
                media_policy,
                media_paths,
                binary_part_digests,
                binary_part_formats,
                resources,
                links,
                warnings,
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
                None,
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
fn stream_header_sdt<R: BufRead>(
    reader: &mut XmlReader<R>,
    part: &str,
    owner_dir: &str,
    rels: &BTreeMap<String, (String, String)>,
    source: &DocumentSource,
    table_ctx: &TableContext<'_>,
    media_policy: MediaPolicy,
    media_paths: &BTreeSet<String>,
    binary_part_digests: &BTreeMap<String, String>,
    binary_part_formats: &BTreeMap<String, String>,
    resources: &mut Vec<Resource>,
    links: &mut Vec<Hyperlink>,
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
                    owner_dir,
                    rels,
                    source,
                    table_ctx,
                    media_policy,
                    media_paths,
                    binary_part_digests,
                    binary_part_formats,
                    resources,
                    links,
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

fn scan_for_data_binding<R: BufRead>(
    reader: &mut XmlReader<R>,
    part: &str,
) -> Result<(), DocsightError> {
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
fn stream_header_paragraph<R: BufRead>(
    reader: &mut XmlReader<R>,
    is_empty: bool,
    path: String,
    owner_dir: &str,
    rels: &BTreeMap<String, (String, String)>,
    order: u32,
    source: &DocumentSource,
    styles: &ResolvedStyles,
    defaults: &ParagraphDefaults,
    theme: &Theme,
    media_policy: MediaPolicy,
    media_paths: &BTreeSet<String>,
    binary_part_digests: &BTreeMap<String, String>,
    binary_part_formats: &BTreeMap<String, String>,
    resources: &mut Vec<Resource>,
    links: &mut Vec<Hyperlink>,
    warnings: &mut Vec<Diagnostic>,
    hstate: &mut HeaderFieldState,
    rounded_measures: &mut usize,
) -> Result<Block, DocsightError> {
    let block_id = source.object_id("hdrp", &path)?;
    let mut props = ParagraphProps::default();
    let mut tokens: Vec<(u64, RunFormat, String)> = Vec::new();
    let mut paragraph_text = String::new();
    let mut active_run: Option<(u64, RunFormat, String)> = None;
    let mut active_run_depth = 0_usize;
    let mut del_depth = 0_usize;
    let mut fld_skip_depth = 0_usize;
    let mut in_t = false;
    let mut in_instr = false;
    let mut p_depth = 0_usize;
    let mut link_stack: Vec<(Option<String>, String, usize)> = Vec::new();
    let mut header_links: Vec<(String, String)> = Vec::new();
    let mut header_embeds: Vec<String> = Vec::new();
    let mut drawings: Vec<DrawingFacts> = Vec::new();
    let mut active_drawings: Vec<ActiveDrawing> = Vec::new();
    let mut vml_watermarks: Vec<VmlWatermarkCandidate> = Vec::new();
    let mut active_vml_watermarks: Vec<ActiveVmlWatermark> = Vec::new();
    let mut dml_watermarks: Vec<DmlWatermarkCandidate> = Vec::new();
    let mut active_dml_watermarks: Vec<ActiveDmlWatermark> = Vec::new();
    let mut pict_depth = 0_usize;
    let mut mc_stack: Vec<McState> = Vec::new();

    if !is_empty {
        loop {
            let (el, child_empty) = match reader.next_event()? {
                XmlEvent::Start(el) => (el, false),
                XmlEvent::Empty(el) => (el, true),
                XmlEvent::Text(chunk) => {
                    for wm in &mut active_dml_watermarks {
                        if wm.in_a_t.is_some() {
                            dml_watermarks[wm.slot].text.push_str(&chunk);
                        }
                    }
                    for drawing in &mut active_drawings {
                        if let Some((axis, _)) = drawing.in_pos_offset {
                            let slot = &mut drawings[drawing.slot];
                            let target = if axis == 0 {
                                &mut slot.offset_x_raw
                            } else {
                                &mut slot.offset_y_raw
                            };
                            target.get_or_insert_with(String::new).push_str(&chunk);
                        }
                    }
                    if del_depth == 0 && fld_skip_depth == 0 {
                        if in_instr
                            && let Some(field) = hstate.fields.last_mut()
                            && field.phase == crate::sections::FieldPhase::Instruction
                        {
                            field.instruction.push_str(&chunk);
                        } else if in_t && !suppresses_text(&hstate.fields) {
                            paragraph_text.push_str(&chunk);
                            for (_, text, _) in &mut link_stack {
                                text.push_str(&chunk);
                            }
                            if let Some((_, _, buf)) = active_run.as_mut() {
                                buf.push_str(&chunk);
                            } else {
                                tokens.push((0, RunFormat::default(), chunk));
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
                    if (name.has_name(W_NS, "del") || name.has_name(W_NS, "moveFrom"))
                        && del_depth > 0
                    {
                        del_depth -= 1;
                    }
                    if fld_skip_depth > 0 && name.has_name(W_NS, "fldSimple") {
                        fld_skip_depth -= 1;
                    }
                    for (_, _, depth) in &mut link_stack {
                        *depth = depth.saturating_sub(1);
                    }
                    if link_stack.last().is_some_and(|(_, _, depth)| *depth == 0)
                        && let Some((Some(target), text, _)) = link_stack.pop()
                        && !text.trim().is_empty()
                    {
                        header_links.push((target, text));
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
                    active_drawings.retain_mut(ActiveDrawing::leave_element);
                    mc_stack.retain_mut(|mc| {
                        mc.depth = mc.depth.saturating_sub(1);
                        mc.depth > 0
                    });
                    active_vml_watermarks.retain_mut(|wm| {
                        wm.depth = wm.depth.saturating_sub(1);
                        wm.depth > 0
                    });
                    active_dml_watermarks.retain_mut(|wm| {
                        if let Some(t_depth) = wm.in_a_t.as_mut() {
                            *t_depth = t_depth.saturating_sub(1);
                            if *t_depth == 0 {
                                wm.in_a_t = None;
                            }
                        }
                        wm.depth = wm.depth.saturating_sub(1);
                        wm.depth > 0
                    });
                    pict_depth = pict_depth.saturating_sub(1);
                    continue;
                }
                XmlEvent::Eof => {
                    return Err(DocsightError::MalformedDocument {
                        message: format!("unclosed header/footer paragraph in {path}"),
                    });
                }
            };

            if p_depth == 0 && el.has_name(W_NS, "pPr") {
                let (p_props, _) = stream_paragraph_properties(
                    reader,
                    child_empty,
                    false,
                    theme,
                    rounded_measures,
                )?;
                props = p_props;
                continue;
            }
            if active_run_depth == 1 && el.has_name(W_NS, "rPr") {
                let (_, fmt) = stream_run_properties(reader, child_empty, theme, rounded_measures)?;
                if let Some((_, run_fmt, _)) = active_run.as_mut() {
                    *run_fmt = fmt;
                }
                continue;
            }

            let mut started_mc = false;
            if el.has_name(MC_NS, "AlternateContent") {
                if !child_empty {
                    started_mc = true;
                }
            } else if el.has_name(MC_NS, "Choice")
                && let Some(state) = mc_stack.last_mut()
                && state.depth == 1
            {
                if !state.choice_taken && mc_choice_supported(reader, &el) {
                    state.choice_taken = true;
                } else {
                    if !child_empty {
                        skip_element(reader)?;
                    }
                    continue;
                }
            } else if el.has_name(MC_NS, "Fallback")
                && let Some(state) = mc_stack.last()
                && state.depth == 1
                && state.choice_taken
            {
                if !child_empty {
                    skip_element(reader)?;
                }
                continue;
            }
            if el.has_name(W_NS, "txbxContent") && !active_drawings.is_empty() {
                warnings.push(Diagnostic {
                    code: "DOCX_SHAPE_VISUAL_OMITTED".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "DrawingML textbox inside header/footer paragraph {path} is not projected"
                    ),
                    effect: "textbox content inside header/footer drawings is omitted from header text and layout".to_owned(),
                    object: Some(block_id),
                    page: None,
                    occurrences: None,
                });
                if !child_empty {
                    skip_element(reader)?;
                }
                continue;
            }

            let mut started_link = false;
            let mut started_drawing = false;
            let mut started_pict = false;
            let mut started_vml_wm = false;
            let mut started_dml_wm = false;
            for active in &mut active_drawings {
                drawings[active.slot].observe_header_figure(&el);
                if el.name.local == "positionH" && !child_empty {
                    active.pos_axis = Some((0, 0));
                } else if el.name.local == "positionV" && !child_empty {
                    active.pos_axis = Some((1, 0));
                } else if el.name.local == "posOffset"
                    && !child_empty
                    && let Some((axis, _)) = active.pos_axis
                {
                    active.in_pos_offset = Some((axis, 0));
                }
            }
            if pict_depth > 0 {
                if el.name.local == "shape" && el.name.namespace.as_deref() == Some(VML_NS) {
                    let id_attr = el.attr_local("id").unwrap_or_default();
                    let spid_attr = el
                        .attr(O_NS, "spid")
                        .or_else(|| el.attr_local("spid"))
                        .unwrap_or_default();
                    if is_vml_watermark_identifier(id_attr)
                        || is_vml_watermark_identifier(spid_attr)
                    {
                        let (width_pt, height_pt, rotation_deg) = el
                            .attr_local("style")
                            .map(parse_vml_style_metrics)
                            .unwrap_or((None, None, None));
                        vml_watermarks.push(VmlWatermarkCandidate {
                            text: None,
                            width_pt,
                            height_pt,
                            rotation_deg,
                        });
                        if !child_empty {
                            started_vml_wm = true;
                        }
                    }
                } else if let Some(active) = active_vml_watermarks.last() {
                    let candidate = &mut vml_watermarks[active.slot];
                    if el.name.local == "textpath" && el.name.namespace.as_deref() == Some(VML_NS) {
                        if let Some(value) = el.attr_local("string")
                            && !value.trim().is_empty()
                        {
                            candidate.text = Some(value.trim().to_owned());
                        }
                    } else if el.name.local == "imagedata"
                        && el.name.namespace.as_deref() == Some(VML_NS)
                        && candidate.text.is_none()
                    {
                        let title = el
                            .attr(O_NS, "title")
                            .or_else(|| el.attr_local("title"))
                            .or_else(|| el.attr_local("alt"))
                            .filter(|value| !value.trim().is_empty())
                            .map(|value| value.trim().to_owned())
                            .or_else(|| {
                                el.attr(R_NS, "id")
                                    .and_then(|rid| rels.get(rid))
                                    .map(|(_, target)| target.clone())
                            });
                        candidate.text = title;
                    }
                }
            }
            for active in &mut active_dml_watermarks {
                let candidate = &mut dml_watermarks[active.slot];
                if el.name.local == "anchor"
                    && el.name.namespace.as_deref() == Some(WP_NS)
                    && matches!(
                        el.attr_local("behindDoc"),
                        Some("1") | Some("true") | Some("TRUE")
                    )
                {
                    candidate.behind_doc = true;
                } else if el.name.local == "extent" && el.name.namespace.as_deref() == Some(WP_NS) {
                    if let Some(cx) = el.attr_local("cx")
                        && let Ok(pt) = emu_to_points(cx, "watermark width")
                        && pt > 0.0
                    {
                        candidate.width_pt = Some(pt);
                    }
                    if let Some(cy) = el.attr_local("cy")
                        && let Ok(pt) = emu_to_points(cy, "watermark height")
                        && pt > 0.0
                    {
                        candidate.height_pt = Some(pt);
                    }
                } else if el.name.local == "docPr" {
                    let descr = el.attr_local("descr");
                    let title = el.attr_local("title");
                    let name = el.attr_local("name");
                    if [descr, title, name]
                        .into_iter()
                        .flatten()
                        .any(|value| value.to_ascii_lowercase().contains("watermark"))
                    {
                        candidate.explicit = true;
                    }
                    if candidate.label_hint.is_none() {
                        candidate.label_hint = descr
                            .or(title)
                            .or(name)
                            .filter(|v| !v.trim().is_empty())
                            .map(|v| v.trim().to_owned());
                    }
                } else if el.name.local == "xfrm"
                    && el.name.namespace.as_deref() == Some(A_NS)
                    && let Some(raw_rot) = el.attr_local("rot")
                    && let Ok(rot) = raw_rot.parse::<f32>()
                    && rot.is_finite()
                {
                    candidate.rotation_deg = Some(rot / 60_000.0);
                } else if el.name.local == "t"
                    && el.name.namespace.as_deref() == Some(A_NS)
                    && !child_empty
                {
                    active.in_a_t = Some(0);
                }
            }
            if el.has_name(W_NS, "drawing") || el.has_name(W_NS, "pict") {
                let mut facts = DrawingFacts::default();
                facts.observe_header_figure(&el);
                drawings.push(facts);
                if !child_empty {
                    started_drawing = true;
                    if el.has_name(W_NS, "pict") {
                        started_pict = true;
                    } else if el.has_name(W_NS, "drawing") {
                        dml_watermarks.push(DmlWatermarkCandidate::default());
                        started_dml_wm = true;
                    }
                }
            }
            if el.has_name(W_NS, "hyperlink") && !child_empty {
                let target = if let Some(r_id) = el.attr(R_NS, "id") {
                    rels.get(r_id).map(|(_, t)| t.clone())
                } else {
                    el.attr_ns_or_local(W_NS, "anchor").map(|a| format!("#{a}"))
                };
                link_stack.push((target, String::new(), 1));
                started_link = true;
            } else if el.name.local == "blip"
                && let Some(embed) = el.attr(R_NS, "embed")
            {
                header_embeds.push(embed.to_owned());
            }

            let enters_del = el.has_name(W_NS, "del") || el.has_name(W_NS, "moveFrom");
            let enters_placeholder_fld = el.has_name(W_NS, "fldSimple")
                && crate::sections::field_placeholder(el.attr(W_NS, "instr").unwrap_or_default())
                    .is_some();

            let mut started_run = false;
            if del_depth == 0 && fld_skip_depth == 0 {
                let previous_len = paragraph_text.len();
                match el.name.local.as_str() {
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
                for active in &mut active_drawings {
                    active.enter_element(&el, child_empty);
                }
                if started_drawing {
                    active_drawings.push(ActiveDrawing::new(drawings.len() - 1));
                }
                if pict_depth > 0 || started_pict {
                    pict_depth += 1;
                }
                for active in &mut active_vml_watermarks {
                    active.depth += 1;
                }
                if started_vml_wm {
                    active_vml_watermarks.push(ActiveVmlWatermark {
                        slot: vml_watermarks.len() - 1,
                        depth: 1,
                    });
                }
                for active in &mut active_dml_watermarks {
                    active.depth += 1;
                    if let Some(t_depth) = active.in_a_t.as_mut() {
                        *t_depth += 1;
                    }
                }
                if started_dml_wm {
                    active_dml_watermarks.push(ActiveDmlWatermark {
                        slot: dml_watermarks.len() - 1,
                        depth: 1,
                        in_a_t: None,
                    });
                }
                for mc in &mut mc_stack {
                    mc.depth += 1;
                }
                if started_mc {
                    mc_stack.push(McState {
                        depth: 1,
                        choice_taken: false,
                    });
                }
                p_depth += 1;
                if active_run_depth > 0 && !started_run {
                    active_run_depth += 1;
                }
                if !link_stack.is_empty() {
                    let skip = usize::from(started_link);
                    let len = link_stack.len();
                    for (_, _, depth) in &mut link_stack[..len - skip] {
                        *depth += 1;
                    }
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

    for (index, (target, text)) in header_links.into_iter().enumerate() {
        let link_path = format!("{path}/link[{}]", index + 1);
        links.push(Hyperlink {
            id: source.object_id("lnk", &link_path)?,
            text,
            is_external: !target.starts_with('#'),
            target,
            page: None,
            bbox: None,
            anchor_path: Some(path.clone()),
            source: SourceSpan::new(link_path),
        });
    }
    for embed in header_embeds {
        if let Some(target) = register_part_image(
            &embed,
            owner_dir,
            rels,
            source,
            media_policy,
            media_paths,
            binary_part_digests,
            resources,
            block_id,
            warnings,
        )? && media_policy == MediaPolicy::HashAndLoad
            && let Some(format) = binary_part_formats.get(&target)
            && !matches!(format.as_str(), "png" | "jpeg")
        {
            warnings.push(Diagnostic {
                code: "DOCX_IMAGE_RASTER_UNAVAILABLE".to_owned(),
                severity: DiagnosticSeverity::Warning,
                message: format!(
                    "embedded {format} image in {path} cannot be rasterized by the selected image decoder"
                ),
                effect: "rendering this image fails explicitly; no replacement pixels are produced"
                    .to_owned(),
                object: Some(block_id),
                page: None,
                occurrences: None,
            });
        }
    }

    for candidate in vml_watermarks {
        let text = candidate.text.unwrap_or_default();
        if text.is_empty() {
            continue;
        }
        hstate.watermarks.push(HeaderWatermark {
            text,
            width_pt: candidate.width_pt,
            height_pt: candidate.height_pt,
            rotation_deg: candidate.rotation_deg,
            subtype: "vml_watermark".to_owned(),
            confidence: 1.0,
        });
    }
    for candidate in dml_watermarks {
        let trimmed_text = candidate.text.trim();
        let is_diagonal = candidate.rotation_deg.is_some_and(is_diagonal_rotation_deg);
        let match_explicit = candidate.behind_doc && candidate.explicit;
        let match_heuristic = candidate.behind_doc && is_diagonal && !trimmed_text.is_empty();
        if !match_explicit && !match_heuristic {
            continue;
        }
        let text = if !trimmed_text.is_empty() {
            trimmed_text.to_owned()
        } else {
            candidate.label_hint.unwrap_or_default()
        };
        if text.is_empty() {
            continue;
        }
        let confidence = if match_explicit { 1.0 } else { 0.85 };
        if !match_explicit {
            warnings.push(Diagnostic {
                code: "DOCX_WATERMARK_INFERRED".to_owned(),
                severity: DiagnosticSeverity::Warning,
                message: format!("header watermark inferred in {path}"),
                effect: "watermark classification was inferred from a behind-document diagonal text shape rather than explicit watermark markers".to_owned(),
                object: Some(block_id),
                page: None,
                occurrences: None,
            });
        }
        hstate.watermarks.push(HeaderWatermark {
            text,
            width_pt: candidate.width_pt,
            height_pt: candidate.height_pt,
            rotation_deg: candidate.rotation_deg,
            subtype: "header_watermark".to_owned(),
            confidence,
        });
    }

    for facts in drawings {
        if let Some(floating) = facts.floating_anchor()?
            && let Some(embed) = facts.embed
        {
            hstate.figure_index = hstate
                .figure_index
                .checked_add(1)
                .ok_or_else(block_count_error)?;
            let fig_path = format!("{path}::fig[{}]", hstate.figure_index);
            let width_pt = facts
                .width
                .as_deref()
                .map(|cx| emu_to_points(cx, "figure width"))
                .transpose()?;
            let height_pt = facts
                .height
                .as_deref()
                .map(|cy| emu_to_points(cy, "figure height"))
                .transpose()?;
            hstate.floating_figures.push(Block {
                id: source.object_id("fig", &fig_path)?,
                kind: BlockKind::Figure,
                page: None,
                bbox: None,
                z_index: 0,
                reading_order: order,
                source: SourceSpan::new(fig_path),
                confidence: 1.0,
                flags: LayoutFlags::default(),
                format: ParagraphFormat::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Figure(FigureBlock {
                    alt_text: facts.alt_text,
                    caption: None,
                    resource_id: Some(embed),
                    width_pt,
                    height_pt,
                    floating: Some(floating),
                }),
            });
        }
    }

    let style_id = props.style_id.or_else(|| defaults.style_id.clone());
    let mut base_run_format = defaults.run_format.clone();
    let mut paragraph_flags_state = defaults.layout_flags;
    let mut block_format = defaults.paragraph_format.clone();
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
        id: block_id,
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
