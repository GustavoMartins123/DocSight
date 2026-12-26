use crate::parser::{
    count_element_rounded_measures, normalize_internal_target, on_off_value, twips_to_points,
};
use crate::xml_stream::{StartElement, XmlEvent, XmlReader};
use docsight_core::{
    Block, Diagnostic, DiagnosticSeverity, DocsightError, DocumentSource, HeaderFooterKind,
    HeaderFooterVariant, ObjectId, Section, SectionHeaderFooter, SectionStart,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const R_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

pub const MAX_SECTION_COLUMNS: u32 = 64;
pub(crate) const PAGE_PLACEHOLDER: &str = "[PAGE]";
pub(crate) const NUMPAGES_PLACEHOLDER: &str = "[NUMPAGES]";
pub(crate) const SECTIONPAGES_PLACEHOLDER: &str = "[SECTIONPAGES]";

#[derive(Clone, Debug, Default)]
pub(crate) struct ParsedHeaderFooter {
    pub text: String,
    pub cached_fields: BTreeSet<String>,
    pub blocks: Vec<Block>,
}

pub(crate) struct SectionLocation<'a> {
    pub index: u32,
    pub source_path: &'a str,
    pub last_block_id: Option<ObjectId>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum FieldPhase {
    Instruction,
    Result,
}

pub(crate) struct OpenField {
    pub instruction: String,
    pub phase: FieldPhase,
    pub placeholder: Option<&'static str>,
}

pub(crate) struct HeaderFooterRef {
    kind: HeaderFooterKind,
    variant: HeaderFooterVariant,
    rel_id: Option<String>,
}

pub(crate) struct SectionSpec {
    start: SectionStart,
    title_page: bool,
    columns: u32,
    column_spacing_pt: Option<f32>,
    column_widths_pt: Option<Vec<f32>>,
    column_spacings_pt: Option<Vec<f32>>,
    equal_width_columns: bool,
    page_width_pt: Option<f32>,
    page_height_pt: Option<f32>,
    margin_top_raw: Option<f32>,
    margin_right_pt: Option<f32>,
    margin_bottom_raw: Option<f32>,
    margin_left_pt: Option<f32>,
    header_distance_raw: Option<f32>,
    footer_distance_raw: Option<f32>,
    gutter_pt: f32,
    page_number_start: Option<u32>,
    page_number_format: Option<String>,
    references: Vec<HeaderFooterRef>,
}

pub(crate) fn even_and_odd_headers(settings: Option<&str>) -> Result<bool, DocsightError> {
    let Some(xml) = settings else {
        return Ok(false);
    };
    let mut reader = XmlReader::new(xml);
    let mut depth = 0_usize;
    let mut enabled = false;
    loop {
        match reader.next_event()? {
            XmlEvent::Start(el) => {
                depth += 1;
                if depth == 2 && el.has_name(W_NS, "evenAndOddHeaders") {
                    enabled = on_off_value(el.attr(W_NS, "val"));
                }
            }
            XmlEvent::Empty(el) => {
                if depth == 1 && el.has_name(W_NS, "evenAndOddHeaders") {
                    enabled = on_off_value(el.attr(W_NS, "val"));
                }
            }
            XmlEvent::End { .. } => {
                depth = depth.saturating_sub(1);
            }
            XmlEvent::Text(_) => {}
            XmlEvent::Eof => return Ok(enabled),
        }
    }
}

pub(crate) fn handle_field_character(
    el: &StartElement<'_>,
    fields: &mut Vec<OpenField>,
    cached_fields: &mut BTreeSet<String>,
    text: &mut String,
) -> Result<(), DocsightError> {
    match el.attr(W_NS, "fldCharType") {
        Some("begin") => fields.push(OpenField {
            instruction: String::new(),
            phase: FieldPhase::Instruction,
            placeholder: None,
        }),
        Some("separate") => {
            if let Some(field) = fields.last_mut()
                && field.phase == FieldPhase::Instruction
            {
                field.phase = FieldPhase::Result;
                field.placeholder = field_placeholder(&field.instruction);
                match field.placeholder {
                    Some(placeholder) => text.push_str(placeholder),
                    None => record_cached_field(&field.instruction, cached_fields),
                }
            }
        }
        Some("end") => {
            if let Some(field) = fields.pop()
                && field.phase == FieldPhase::Instruction
            {
                match field_placeholder(&field.instruction) {
                    Some(placeholder) => text.push_str(placeholder),
                    None => record_cached_field(&field.instruction, cached_fields),
                }
            }
        }
        Some(other) => {
            return Err(DocsightError::MalformedDocument {
                message: format!("header or footer field character type {other} is not defined"),
            });
        }
        None => {
            return Err(DocsightError::MalformedDocument {
                message: "header or footer field character has no fldCharType".to_owned(),
            });
        }
    }
    Ok(())
}

pub(crate) fn suppresses_text(fields: &[OpenField]) -> bool {
    fields.iter().any(|field| {
        field.phase == FieldPhase::Instruction
            || (field.phase == FieldPhase::Result && field.placeholder.is_some())
    })
}

pub(crate) fn field_placeholder(instruction: &str) -> Option<&'static str> {
    let keyword = instruction.split_whitespace().next()?.to_ascii_uppercase();
    match keyword.as_str() {
        "PAGE" => Some(PAGE_PLACEHOLDER),
        "NUMPAGES" => Some(NUMPAGES_PLACEHOLDER),
        "SECTIONPAGES" => Some(SECTIONPAGES_PLACEHOLDER),
        _ => None,
    }
}

fn record_cached_field(instruction: &str, cached_fields: &mut BTreeSet<String>) {
    if let Some(keyword) = instruction.split_whitespace().next() {
        cached_fields.insert(keyword.to_ascii_uppercase());
    }
}

impl Default for SectionSpec {
    fn default() -> Self {
        Self {
            start: SectionStart::NextPage,
            title_page: false,
            columns: 1,
            column_spacing_pt: None,
            column_widths_pt: None,
            column_spacings_pt: None,
            equal_width_columns: true,
            page_width_pt: None,
            page_height_pt: None,
            margin_top_raw: None,
            margin_right_pt: None,
            margin_bottom_raw: None,
            margin_left_pt: None,
            header_distance_raw: None,
            footer_distance_raw: None,
            gutter_pt: 0.0,
            page_number_start: None,
            page_number_format: None,
            references: Vec::new(),
        }
    }
}

pub(crate) fn stream_section_spec(
    reader: &mut XmlReader<'_>,
    rounded_measures: &mut usize,
) -> Result<SectionSpec, DocsightError> {
    let mut spec = SectionSpec::default();
    let mut depth = 1_usize;
    let mut in_cols = false;
    let mut raw_col_widths = Vec::new();
    let mut raw_col_spacings = Vec::new();
    loop {
        let (el, is_empty) = match reader.next_event()? {
            XmlEvent::Start(el) => (el, false),
            XmlEvent::Empty(el) => (el, true),
            XmlEvent::End { name, .. } => {
                if depth == 2 && name.has_name(W_NS, "cols") {
                    in_cols = false;
                }
                depth -= 1;
                if depth == 0 {
                    if !raw_col_widths.is_empty() && !spec.equal_width_columns {
                        spec.columns = u32::try_from(raw_col_widths.len()).map_err(|_| {
                            DocsightError::ResourceLimit {
                                resource: "section column count".to_owned(),
                                limit: u64::from(MAX_SECTION_COLUMNS),
                            }
                        })?;
                        spec.column_widths_pt = Some(raw_col_widths);
                        if !raw_col_spacings.is_empty() {
                            spec.column_spacings_pt = Some(raw_col_spacings);
                        }
                    } else if !raw_col_widths.is_empty() {
                        spec.column_widths_pt = Some(raw_col_widths);
                        if !raw_col_spacings.is_empty() {
                            spec.column_spacings_pt = Some(raw_col_spacings);
                        }
                    }
                    return Ok(spec);
                }
                continue;
            }
            XmlEvent::Text(_) => continue,
            XmlEvent::Eof => {
                return Err(DocsightError::MalformedDocument {
                    message: "invalid OOXML: unclosed sectPr element".to_owned(),
                });
            }
        };
        *rounded_measures += count_element_rounded_measures(&el);
        if depth == 1 {
            if el.has_name(W_NS, "cols") && !is_empty {
                in_cols = true;
            }
            apply_section_child(&mut spec, &el)?;
        } else if depth == 2 && in_cols && el.has_name(W_NS, "col") {
            let width = el
                .attr(W_NS, "w")
                .map(|value| twips_to_points(value, "section column width"))
                .transpose()?
                .ok_or_else(|| DocsightError::MalformedDocument {
                    message: "section column definition has no width".to_owned(),
                })?;
            if width <= 0.0 {
                return Err(DocsightError::MalformedDocument {
                    message: "section column width must be positive".to_owned(),
                });
            }
            let space = el
                .attr(W_NS, "space")
                .map(|value| twips_to_points(value, "section column spacing"))
                .transpose()?
                .unwrap_or(0.0);
            if space < 0.0 {
                return Err(DocsightError::MalformedDocument {
                    message: "section column spacing must not be negative".to_owned(),
                });
            }
            if raw_col_widths.len() >= MAX_SECTION_COLUMNS as usize {
                return Err(DocsightError::ResourceLimit {
                    resource: "section column count".to_owned(),
                    limit: u64::from(MAX_SECTION_COLUMNS),
                });
            }
            raw_col_widths.push(width);
            raw_col_spacings.push(space);
        }
        if !is_empty {
            depth += 1;
        }
    }
}

fn apply_section_child(spec: &mut SectionSpec, el: &StartElement<'_>) -> Result<(), DocsightError> {
    if el.name.namespace.as_deref() != Some(W_NS) {
        return Ok(());
    }
    match el.name.local {
        "type" => {
            if let Some(value) = el.attr(W_NS, "val") {
                spec.start = match value {
                    "nextPage" => SectionStart::NextPage,
                    "continuous" => SectionStart::Continuous,
                    "evenPage" => SectionStart::EvenPage,
                    "oddPage" => SectionStart::OddPage,
                    "nextColumn" => SectionStart::NextColumn,
                    other => {
                        return Err(DocsightError::MalformedDocument {
                            message: format!("section break type {other} is not defined"),
                        });
                    }
                };
            }
        }
        "titlePg" => {
            spec.title_page = on_off_value(el.attr(W_NS, "val"));
        }
        "cols" => {
            if let Some(value) = el.attr(W_NS, "num") {
                spec.columns = match value.trim().parse::<u32>() {
                    Ok(columns) if (1..=MAX_SECTION_COLUMNS).contains(&columns) => columns,
                    _ => {
                        return Err(DocsightError::MalformedDocument {
                            message: format!(
                                "section column count {value} is not a positive integer"
                            ),
                        });
                    }
                };
            }
            if let Some(value) = el.attr(W_NS, "space") {
                spec.column_spacing_pt = Some(twips_to_points(value, "section column spacing")?);
            }
            if let Some(value) = el.attr(W_NS, "equalWidth") {
                spec.equal_width_columns = on_off_value(Some(value));
            }
        }
        "pgSz" => {
            spec.page_width_pt = el
                .attr(W_NS, "w")
                .map(|value| twips_to_points(value, "section page width"))
                .transpose()?;
            spec.page_height_pt = el
                .attr(W_NS, "h")
                .map(|value| twips_to_points(value, "section page height"))
                .transpose()?;
        }
        "pgMar" => {
            spec.margin_top_raw = el
                .attr(W_NS, "top")
                .map(|value| twips_to_points(value, "section top margin"))
                .transpose()?;
            spec.margin_right_pt = el
                .attr(W_NS, "right")
                .map(|value| twips_to_points(value, "section right margin"))
                .transpose()?;
            spec.margin_bottom_raw = el
                .attr(W_NS, "bottom")
                .map(|value| twips_to_points(value, "section bottom margin"))
                .transpose()?;
            spec.margin_left_pt = el
                .attr(W_NS, "left")
                .map(|value| twips_to_points(value, "section left margin"))
                .transpose()?;
            spec.header_distance_raw = el
                .attr(W_NS, "header")
                .map(|value| twips_to_points(value, "section header distance"))
                .transpose()?;
            spec.footer_distance_raw = el
                .attr(W_NS, "footer")
                .map(|value| twips_to_points(value, "section footer distance"))
                .transpose()?;
            spec.gutter_pt = el
                .attr(W_NS, "gutter")
                .map(|value| twips_to_points(value, "section gutter"))
                .transpose()?
                .unwrap_or(0.0);
            if spec.gutter_pt < 0.0 {
                return Err(DocsightError::MalformedDocument {
                    message: "section gutter must not be negative".to_owned(),
                });
            }
        }
        "pgNumType" => {
            if let Some(value) = el.attr(W_NS, "start") {
                spec.page_number_start = Some(value.trim().parse::<u32>().map_err(|_| {
                    DocsightError::MalformedDocument {
                        message: format!("section page number start {value} is not an integer"),
                    }
                })?);
            }
            spec.page_number_format = el.attr(W_NS, "fmt").map(str::to_owned);
        }
        "headerReference" => {
            spec.references.push(HeaderFooterRef {
                kind: HeaderFooterKind::Header,
                variant: reference_variant(el)?,
                rel_id: el.attr(R_NS, "id").map(str::to_owned),
            });
        }
        "footerReference" => {
            spec.references.push(HeaderFooterRef {
                kind: HeaderFooterKind::Footer,
                variant: reference_variant(el)?,
                rel_id: el.attr(R_NS, "id").map(str::to_owned),
            });
        }
        _ => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_section(
    spec: SectionSpec,
    location: SectionLocation<'_>,
    previous: Option<&Section>,
    source: &DocumentSource,
    doc_dir: &str,
    rels: &BTreeMap<String, (String, String)>,
    even_and_odd: bool,
    resolve_part: &mut impl FnMut(&str) -> Result<Option<Arc<ParsedHeaderFooter>>, DocsightError>,
    warnings: &mut Vec<Diagnostic>,
) -> Result<Section, DocsightError> {
    let id = source.object_id("sect", location.source_path)?;
    let mut section = Section {
        id,
        section_index: location.index,
        page_width_pt: spec.page_width_pt,
        page_height_pt: spec.page_height_pt,
        margin_top_pt: normalize_vertical_measure(
            spec.margin_top_raw,
            &id,
            location.index,
            "pgMar/@top",
            warnings,
        ),
        margin_right_pt: spec.margin_right_pt,
        margin_bottom_pt: normalize_vertical_measure(
            spec.margin_bottom_raw,
            &id,
            location.index,
            "pgMar/@bottom",
            warnings,
        ),
        margin_left_pt: spec.margin_left_pt,
        header_text: None,
        footer_text: None,
        start: spec.start,
        title_page: spec.title_page,
        even_and_odd_headers: even_and_odd,
        header_distance_pt: normalize_vertical_measure(
            spec.header_distance_raw,
            &id,
            location.index,
            "pgMar/@header",
            warnings,
        ),
        footer_distance_pt: normalize_vertical_measure(
            spec.footer_distance_raw,
            &id,
            location.index,
            "pgMar/@footer",
            warnings,
        ),
        columns: spec.columns,
        column_spacing_pt: spec.column_spacing_pt,
        column_widths_pt: spec.column_widths_pt,
        column_spacings_pt: spec.column_spacings_pt,
        gutter_pt: spec.gutter_pt,
        page_number_start: spec.page_number_start,
        page_number_format: spec.page_number_format,
        headers_footers: Vec::new(),
        last_block_id: location.last_block_id,
    };
    let mut missing = Vec::new();
    if section.page_width_pt.is_none() {
        missing.push("pgSz/@w");
    }
    if section.page_height_pt.is_none() {
        missing.push("pgSz/@h");
    }
    for (value, name) in [
        (section.margin_top_pt, "pgMar/@top"),
        (section.margin_right_pt, "pgMar/@right"),
        (section.margin_bottom_pt, "pgMar/@bottom"),
        (section.margin_left_pt, "pgMar/@left"),
    ] {
        if value.is_none() {
            missing.push(name);
        }
    }
    section.headers_footers = section_headers_footers(
        &spec.references,
        &id,
        previous,
        doc_dir,
        rels,
        resolve_part,
        warnings,
    )?;
    section.header_text = default_text(&section, HeaderFooterKind::Header);
    section.footer_text = default_text(&section, HeaderFooterKind::Footer);
    if section
        .headers_footers
        .iter()
        .any(|entry| !entry.text.trim().is_empty())
    {
        if section.header_distance_pt.is_none() {
            missing.push("pgMar/@header");
        }
        if section.footer_distance_pt.is_none() {
            missing.push("pgMar/@footer");
        }
    }
    if !missing.is_empty() {
        warnings.push(section_warning(
            "DOCX_SECTION_GEOMETRY_DEFAULTED",
            &id,
            format!("section {} omits {}", location.index, missing.join(", ")),
            "omitted page size uses Letter 612x792 pt, omitted margins use 72 pt and omitted header or footer distances use 36 pt",
        ));
    }
    Ok(section)
}

pub(crate) fn defaulted_section(
    source: &DocumentSource,
    index: u32,
    source_path: &str,
    last_block_id: Option<ObjectId>,
    even_and_odd: bool,
) -> Result<Section, DocsightError> {
    Ok(Section {
        id: source.object_id("sect", source_path)?,
        section_index: index,
        page_width_pt: Some(612.0),
        page_height_pt: Some(792.0),
        margin_top_pt: Some(72.0),
        margin_right_pt: Some(72.0),
        margin_bottom_pt: Some(72.0),
        margin_left_pt: Some(72.0),
        header_text: None,
        footer_text: None,
        start: SectionStart::NextPage,
        title_page: false,
        even_and_odd_headers: even_and_odd,
        header_distance_pt: None,
        footer_distance_pt: None,
        columns: 1,
        column_spacing_pt: None,
        column_widths_pt: None,
        column_spacings_pt: None,
        gutter_pt: 0.0,
        page_number_start: None,
        page_number_format: None,
        headers_footers: Vec::new(),
        last_block_id,
    })
}

fn normalize_vertical_measure(
    value: Option<f32>,
    section_id: &ObjectId,
    section_index: u32,
    attribute: &str,
    warnings: &mut Vec<Diagnostic>,
) -> Option<f32> {
    value.map(|raw| {
        if raw < 0.0 {
            let normalized = raw.abs();
            warnings.push(section_warning(
                "DOCX_SECTION_NEGATIVE_MARGIN_NORMALIZED",
                section_id,
                format!(
                    "section {section_index} has negative {attribute} ({raw} pt); using {normalized} pt"
                ),
                "the negative vertical margin or header/footer distance was normalized to its absolute value",
            ));
            normalized
        } else {
            raw
        }
    })
}

fn section_headers_footers(
    references: &[HeaderFooterRef],
    section_id: &ObjectId,
    previous: Option<&Section>,
    doc_dir: &str,
    rels: &BTreeMap<String, (String, String)>,
    resolve_part: &mut impl FnMut(&str) -> Result<Option<Arc<ParsedHeaderFooter>>, DocsightError>,
    warnings: &mut Vec<Diagnostic>,
) -> Result<Vec<SectionHeaderFooter>, DocsightError> {
    let mut entries: BTreeMap<(HeaderFooterKind, HeaderFooterVariant), SectionHeaderFooter> =
        BTreeMap::new();
    for reference in references {
        let resolved_name = reference
            .rel_id
            .as_deref()
            .and_then(|rel_id| rels.get(rel_id))
            .and_then(|(_, target)| normalize_internal_target(doc_dir, target));
        let resolved_part = match resolved_name.as_deref() {
            Some(part_name) => resolve_part(part_name)?.map(|parsed| (part_name, parsed)),
            None => None,
        };
        let Some((part_name, content)) = resolved_part else {
            warnings.push(section_warning(
                "DOCX_HEADER_FOOTER_UNRESOLVED",
                section_id,
                format!(
                    "a {} reference in section {} does not resolve to a package part",
                    kind_name(reference.kind),
                    section_id
                ),
                "the header or footer content of this reference is unavailable and is not projected onto pages",
            ));
            continue;
        };
        if !content.cached_fields.is_empty() {
            warnings.push(section_warning(
                "DOCX_HEADER_FOOTER_FIELD_CACHED",
                section_id,
                format!(
                    "/{part_name} contains fields that are not recomputed: {}",
                    content
                        .cached_fields
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                "those fields show the result cached in the document, which may be stale on each page",
            ));
        }
        let replaced = entries.insert(
            (reference.kind, reference.variant),
            SectionHeaderFooter {
                kind: reference.kind,
                variant: reference.variant,
                part: format!("/{part_name}"),
                text: content.text.clone(),
                inherited: false,
                blocks: content.blocks.clone(),
            },
        );
        if replaced.is_some() {
            return Err(DocsightError::MalformedDocument {
                message: format!(
                    "section {section_id} declares duplicate {} {} references",
                    kind_name(reference.kind),
                    variant_name(reference.variant)
                ),
            });
        }
    }
    if let Some(previous) = previous {
        for inherited in &previous.headers_footers {
            entries
                .entry((inherited.kind, inherited.variant))
                .or_insert_with(|| SectionHeaderFooter {
                    inherited: true,
                    ..inherited.clone()
                });
        }
    }
    Ok(entries.into_values().collect())
}

fn reference_variant(el: &StartElement<'_>) -> Result<HeaderFooterVariant, DocsightError> {
    match el.attr(W_NS, "type") {
        None | Some("default") => Ok(HeaderFooterVariant::Default),
        Some("first") => Ok(HeaderFooterVariant::First),
        Some("even") => Ok(HeaderFooterVariant::Even),
        Some(other) => Err(DocsightError::MalformedDocument {
            message: format!("header or footer reference type {other} is not defined"),
        }),
    }
}

fn default_text(section: &Section, kind: HeaderFooterKind) -> Option<String> {
    section
        .header_footer(kind, HeaderFooterVariant::Default)
        .map(|entry| entry.text.clone())
        .filter(|text| !text.trim().is_empty())
}

fn kind_name(kind: HeaderFooterKind) -> &'static str {
    match kind {
        HeaderFooterKind::Header => "header",
        HeaderFooterKind::Footer => "footer",
    }
}

fn variant_name(variant: HeaderFooterVariant) -> &'static str {
    match variant {
        HeaderFooterVariant::Default => "default",
        HeaderFooterVariant::First => "first",
        HeaderFooterVariant::Even => "even",
    }
}

fn section_warning(code: &str, section_id: &ObjectId, message: String, effect: &str) -> Diagnostic {
    Diagnostic {
        code: code.to_owned(),
        severity: DiagnosticSeverity::Warning,
        message,
        effect: effect.to_owned(),
        object: Some(*section_id),
        page: None,
        occurrences: None,
    }
}
