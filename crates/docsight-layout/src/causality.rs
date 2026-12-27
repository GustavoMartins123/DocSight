use crate::doctor::FontDoctorStatus;
use crate::geometry::{SectionGeometry, section_ranges};
use crate::headers::{HeaderFooterCache, LayoutHints};
use crate::layout::{
    MAX_LAYOUT_STABILIZATION_PASSES, compute_layout_hints, measure_block_summaries,
};
use crate::measure::{Measured, measure_block};
use crate::paginate::{
    PaginationAction, PaginationRecord, build_keep_chains, paginate_with_causality,
};
use docsight_core::{
    Block, BlockContent, Diagnostic, DocsightError, Document, DocumentObject, ResourceBudget,
    Style, TextAlignment,
};
use docsight_fonts::{DEFAULT_FAMILY, FontBook};
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StyleChainEntry {
    pub style_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub based_on: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_family: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_size_pt: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bold: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub italic: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DirectStyleOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alignment: Option<TextAlignment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_before_pt: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_after_pt: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_height_pt: Option<f32>,
    pub exact_line_height: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_spacing: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indent_left_pt: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indent_right_pt: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indent_first_line_pt: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contextual_spacing: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ResolvedFontMetric {
    pub requested_family: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_family: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_sha256: Option<String>,
    pub status: FontDoctorStatus,
    pub size_pt: f32,
    pub bold: bool,
    pub italic: bool,
    pub ascent_pt: f32,
    pub descent_pt: f32,
    pub line_gap_pt: f32,
    pub line_height_pt: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LineBreakEntry {
    pub index: usize,
    pub start_char: usize,
    pub char_count: usize,
    pub width_pt: f32,
    pub limit_pt: f32,
    pub ends_with_hard_break: bool,
    pub base_rtl: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LineBreakSummary {
    pub line_count: usize,
    pub wrap_policy: &'static str,
    pub hyphenation_supported: bool,
    pub bidi_enabled: bool,
    pub lines: Vec<LineBreakEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TableSizingCausality {
    pub rows: u32,
    pub columns: u32,
    pub header_rows: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_column_widths_pt: Option<Vec<f32>>,
    pub effective_column_widths_pt: Vec<f32>,
    pub available_width_pt: f32,
    pub scale_factor: f32,
    pub cant_split_rows: Vec<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct PaginationRulesSnapshot {
    pub keep_with_next: bool,
    pub keep_lines: bool,
    pub widow_control: bool,
    pub page_break_before: bool,
    pub break_after: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SectionGeometrySnapshot {
    pub section_index: u32,
    pub page_width_pt: f32,
    pub page_height_pt: f32,
    pub margin_top_pt: f32,
    pub margin_right_pt: f32,
    pub margin_bottom_pt: f32,
    pub margin_left_pt: f32,
    pub columns: u32,
    pub content_width_pt: f32,
    pub content_height_pt: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DocxLayoutCausality {
    pub object_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_block_id: Option<String>,
    pub layout_mode: &'static str,
    pub style_chain: Vec<StyleChainEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direct_overrides: Option<DirectStyleOverrides>,
    pub fonts: Vec<ResolvedFontMetric>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_line_width_pt: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_breaks: Option<LineBreakSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table_sizing: Option<TableSizingCausality>,
    pub rules: PaginationRulesSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<SectionGeometrySnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_height_before_pt: Option<f32>,
    pub pagination_action: PaginationAction,
    pub pages_occupied: Vec<u32>,
    pub warnings: Vec<Diagnostic>,
}

pub fn explain_docx_layout(
    document: &Document,
    fonts: &FontBook,
    budget: &ResourceBudget,
    object_id: &str,
) -> Result<Option<DocxLayoutCausality>, DocsightError> {
    let Some(resolved) = document.resolve_object(object_id)? else {
        return Ok(None);
    };
    let (target_block, anchor_block, container_block) = match resolved {
        DocumentObject::Block { block, container } => {
            let anchor = container.unwrap_or(block);
            (Some(block), Some(anchor), container)
        }
        DocumentObject::TableCell { table, .. } => (Some(table), Some(table), Some(table)),
        DocumentObject::Overlay(_) | DocumentObject::Hyperlink(_) => (None, None, None),
    };
    let container_block_id = container_block.map(|c| c.id.as_str().to_owned());
    let ranges = section_ranges(document)?;
    let mut geometries = Vec::with_capacity(document.sections.len());
    let mut geometry_warnings = Vec::new();
    for section in &document.sections {
        let (geom, warnings) = SectionGeometry::from_section(section)?;
        geometries.push(geom);
        geometry_warnings.extend(warnings);
    }
    let (measured, _contextual) = measure_block_summaries(document, &ranges, &geometries, fonts)?;
    let keep_chains = build_keep_chains(document, &measured, &ranges);
    let mut header_cache = HeaderFooterCache::default();
    let mut hints = LayoutHints {
        total: 1,
        sections: vec![1; document.sections.len()],
    };
    let mut records: Vec<PaginationRecord> = Vec::new();
    let mut stabilized = false;
    for _ in 0..MAX_LAYOUT_STABILIZATION_PASSES {
        let plan = paginate_with_causality(
            document,
            &ranges,
            &geometries,
            &measured,
            &keep_chains,
            fonts,
            &hints,
            &mut header_cache,
            budget.max_pages,
            &mut records,
        )?;
        let actual = compute_layout_hints(&plan, document.sections.len())?;
        if hints == actual {
            stabilized = true;
            break;
        }
        hints = actual;
    }
    if !stabilized {
        return Err(DocsightError::ResourceLimit {
            resource: "DOCX pagination stabilization passes".to_owned(),
            limit: MAX_LAYOUT_STABILIZATION_PASSES as u64,
        });
    }

    let anchor_index = anchor_block.and_then(|anchor| {
        document
            .blocks
            .iter()
            .position(|candidate| candidate.id == anchor.id)
    });
    let pagination_record =
        anchor_index.and_then(|idx| records.iter().find(|rec| rec.block_index == idx));
    let section_idx = pagination_record.map(|rec| rec.section).or_else(|| {
        anchor_index.and_then(|idx| {
            ranges
                .iter()
                .find(|range| range.blocks.contains(&idx))
                .map(|range| range.section)
        })
    });
    let section_snapshot = section_idx.and_then(|idx| {
        let sec = document.sections.get(idx)?;
        let geom = geometries.get(idx)?;
        Some(SectionGeometrySnapshot {
            section_index: sec.section_index,
            page_width_pt: geom.page_width,
            page_height_pt: geom.page_height,
            margin_top_pt: geom.margin_top,
            margin_right_pt: geom.margin_right,
            margin_bottom_pt: geom.margin_bottom,
            margin_left_pt: geom.margin_left,
            columns: geom.columns,
            content_width_pt: geom.content_width(),
            content_height_pt: geom.content_height(),
        })
    });

    let style_id = target_block.and_then(|block| match &block.content {
        BlockContent::Paragraph(p) => p.style_id.as_deref(),
        BlockContent::Heading(h) => h.style_id.as_deref(),
        BlockContent::ListItem(item) => item.style_id.as_deref(),
        _ => None,
    });
    let style_chain = build_style_chain(&document.styles, style_id);
    let direct_overrides = target_block.and_then(|block| {
        if block.format.is_default() {
            None
        } else {
            Some(DirectStyleOverrides {
                alignment: block.format.alignment,
                space_before_pt: block.format.space_before_pt,
                space_after_pt: block.format.space_after_pt,
                line_height_pt: block.format.line_height_pt,
                exact_line_height: block.format.exact_line_height,
                line_spacing: block.format.line_spacing,
                indent_left_pt: block.format.indent_left_pt,
                indent_right_pt: block.format.indent_right_pt,
                indent_first_line_pt: block.format.indent_first_line_pt,
                contextual_spacing: block.format.contextual_spacing,
            })
        }
    });

    let mut font_metrics = Vec::new();
    let mut line_breaks = None;
    let mut available_line_width_pt = None;
    let mut table_sizing = None;
    if let (Some(block), Some(idx)) = (target_block, section_idx)
        && let Some(geom) = geometries.get(idx)
    {
        let measure_geom = if let Some(container) = container_block
            && container.id != block.id
        {
            resolve_containing_cell_geometry(container, block.id.as_str(), geom)?
                .unwrap_or_else(|| geom.clone())
        } else {
            geom.clone()
        };
        available_line_width_pt = Some(measure_geom.content_width());
        if matches!(block.content, BlockContent::Table(_)) {
            table_sizing = compute_table_sizing(block, &measure_geom);
        }
        collect_block_font_metrics(block, document, fonts, &mut font_metrics)?;
        if !matches!(
            block.content,
            BlockContent::Table(_) | BlockContent::Figure(_) | BlockContent::Shape(_)
        ) {
            let measured_block = measure_block(
                block,
                &measure_geom,
                &document.styles,
                &document.resources,
                fonts,
                &document.font_table,
            )?;
            if let Measured::Text(text_metrics) = measured_block {
                let lines = text_metrics
                    .lines
                    .iter()
                    .enumerate()
                    .map(|(index, line)| LineBreakEntry {
                        index,
                        start_char: line.start_char,
                        char_count: line.text.chars().count(),
                        width_pt: line.width,
                        limit_pt: line.line_limit,
                        ends_with_hard_break: line.ends_with_hard_break,
                        base_rtl: line.base_rtl,
                    })
                    .collect();
                line_breaks = Some(LineBreakSummary {
                    line_count: text_metrics.lines.len(),
                    wrap_policy: "greedy_grapheme_boundary",
                    hyphenation_supported: false,
                    bidi_enabled: true,
                    lines,
                });
            }
        }
    }

    let rules = target_block.map_or(
        PaginationRulesSnapshot {
            keep_with_next: false,
            keep_lines: false,
            widow_control: false,
            page_break_before: false,
            break_after: false,
        },
        |block| PaginationRulesSnapshot {
            keep_with_next: block.flags.keep_with_next,
            keep_lines: block.flags.keep_lines,
            widow_control: block.flags.widow_control,
            page_break_before: block.flags.page_break_before,
            break_after: block.flags.break_after,
        },
    );

    let mut warnings = geometry_warnings;
    if let Some(rec) = pagination_record {
        warnings.extend(rec.warnings.iter().cloned());
    }
    let pages_occupied = pagination_record
        .map(|rec| rec.pages_occupied.clone())
        .unwrap_or_else(|| resolved.page().into_iter().collect());
    let pagination_action =
        pagination_record.map_or(PaginationAction::PlacedInFlow, |rec| rec.action);

    Ok(Some(DocxLayoutCausality {
        object_id: object_id.to_owned(),
        container_block_id,
        layout_mode: "docx_flow_pagination",
        style_chain,
        direct_overrides,
        fonts: font_metrics,
        available_line_width_pt,
        line_breaks,
        table_sizing,
        rules,
        section: section_snapshot,
        remaining_height_before_pt: pagination_record.map(|rec| rec.remaining_height_before_pt),
        pagination_action,
        pages_occupied,
        warnings,
    }))
}

fn build_style_chain(styles: &[Style], style_id: Option<&str>) -> Vec<StyleChainEntry> {
    let mut chain = Vec::new();
    let mut seen = BTreeSet::new();
    let mut current = style_id;
    while let Some(id) = current {
        if !seen.insert(id.to_owned()) {
            break;
        }
        let Some(style) = styles.iter().find(|candidate| candidate.id == id) else {
            break;
        };
        chain.push(StyleChainEntry {
            style_id: style.id.clone(),
            name: style.name.clone(),
            based_on: style.based_on.clone(),
            font_family: style.font_family.clone(),
            font_size_pt: style.font_size_pt,
            bold: style.bold,
            italic: style.italic,
        });
        current = style.based_on.as_deref();
    }
    chain
}

fn resolve_table_effective_widths(
    table: &docsight_core::TableBlock,
    geom: &SectionGeometry,
) -> Result<(Vec<f32>, f32), DocsightError> {
    let columns = usize::try_from(table.columns).map_err(|_| DocsightError::MalformedDocument {
        message: "table column count exceeds platform bounds".to_owned(),
    })?;
    if columns == 0 {
        return Err(DocsightError::MalformedDocument {
            message: "table grid dimensions must be non-empty".to_owned(),
        });
    }
    let available = geom.content_width();
    match &table.column_widths_pt {
        Some(widths)
            if widths.len() == columns && widths.iter().all(|w| w.is_finite() && *w > 0.0) =>
        {
            let total: f32 = widths.iter().sum();
            let scale = (available / total).min(1.0);
            Ok((widths.iter().map(|w| *w * scale).collect(), scale))
        }
        Some(_) => Err(DocsightError::MalformedDocument {
            message: "table grid widths disagree with its columns".to_owned(),
        }),
        None => Ok((vec![available / columns as f32; columns], 1.0)),
    }
}

fn resolve_containing_cell_geometry(
    container: &Block,
    target_id: &str,
    geom: &SectionGeometry,
) -> Result<Option<SectionGeometry>, DocsightError> {
    let BlockContent::Table(table) = &container.content else {
        return Ok(None);
    };
    let (widths, _) = resolve_table_effective_widths(table, geom)?;
    for cell in &table.cells {
        let start = usize::try_from(cell.column).map_err(|_| DocsightError::MalformedDocument {
            message: "cell column exceeds platform bounds".to_owned(),
        })?;
        let end_col = cell.column.checked_add(cell.column_span).ok_or_else(|| {
            DocsightError::MalformedDocument {
                message: "cell column span overflows".to_owned(),
            }
        })?;
        let end = usize::try_from(end_col).map_err(|_| DocsightError::MalformedDocument {
            message: "cell column span exceeds platform bounds".to_owned(),
        })?;
        let width: f32 = widths
            .get(start..end)
            .ok_or_else(|| DocsightError::MalformedDocument {
                message: "cell extends beyond table grid".to_owned(),
            })?
            .iter()
            .sum();
        let [_top, right, _bottom, left] = cell.format.padding_pt;
        if cell
            .format
            .padding_pt
            .iter()
            .any(|value| !value.is_finite() || *value < 0.0)
            || width <= left + right
        {
            return Err(DocsightError::MalformedDocument {
                message: "table cell leaves no text area after margins".to_owned(),
            });
        }
        let cell_geometry = SectionGeometry {
            page_width: width,
            margin_left: left,
            margin_right: right,
            columns: 1,
            column_gap: 0.0,
            column_widths: None,
            column_spacings: None,
            ..geom.clone()
        };
        for child in &cell.blocks {
            if child.id.as_str() == target_id {
                return Ok(Some(cell_geometry));
            }
            if let Some(nested) =
                resolve_containing_cell_geometry(child, target_id, &cell_geometry)?
            {
                return Ok(Some(nested));
            }
        }
    }
    Ok(None)
}

fn compute_table_sizing(block: &Block, geom: &SectionGeometry) -> Option<TableSizingCausality> {
    let BlockContent::Table(table) = &block.content else {
        return None;
    };
    let available = geom.content_width();
    let (effective, scale_factor) = resolve_table_effective_widths(table, geom).ok()?;
    Some(TableSizingCausality {
        rows: table.rows,
        columns: table.columns,
        header_rows: table.header_rows,
        declared_column_widths_pt: table.column_widths_pt.clone(),
        effective_column_widths_pt: effective,
        available_width_pt: available,
        scale_factor,
        cant_split_rows: table.cant_split_rows.clone(),
    })
}

fn collect_block_font_metrics(
    block: &Block,
    document: &Document,
    fonts: &FontBook,
    out: &mut Vec<ResolvedFontMetric>,
) -> Result<(), DocsightError> {
    let style_id = match &block.content {
        BlockContent::Paragraph(p) => p.style_id.as_deref(),
        BlockContent::Heading(h) => h.style_id.as_deref(),
        BlockContent::ListItem(item) => item.style_id.as_deref(),
        _ => None,
    };
    let style = style_id.and_then(|id| document.styles.iter().find(|s| s.id == id));
    let (default_size, default_bold) = match &block.content {
        BlockContent::Heading(heading) => {
            let size = match heading.level {
                1 => 16.0_f32,
                2 => 13.0_f32,
                _ => 12.0_f32,
            };
            (size, true)
        }
        BlockContent::Note(_) => (9.0_f32, false),
        _ => (11.0_f32, false),
    };
    let base_family = style
        .and_then(|s| s.font_family.as_deref())
        .unwrap_or(DEFAULT_FAMILY);
    let base_size = style.and_then(|s| s.font_size_pt).unwrap_or(default_size);
    let base_bold = style.and_then(|s| s.bold).unwrap_or(default_bold);
    let base_italic = style.and_then(|s| s.italic).unwrap_or(false);
    let alt_for = |family: &str| -> Option<String> {
        document
            .font_table
            .iter()
            .find(|decl| decl.name.eq_ignore_ascii_case(family))
            .and_then(|decl| decl.alt_name.clone())
    };
    let mut seen = BTreeSet::new();
    let mut push_metric =
        |family: &str, size_pt: f32, bold: bool, italic: bool| -> Result<(), DocsightError> {
            let key = (family.to_lowercase(), size_pt.to_bits(), bold, italic);
            if !seen.insert(key) {
                return Ok(());
            }
            let resolution =
                fonts.resolve_with_status(family, bold, italic, alt_for(family).as_deref());
            let (asc, desc, gap) = fonts.face_metrics(family, bold, italic)?;
            let ascent_pt = asc * size_pt;
            let descent_pt = desc * size_pt;
            let line_gap_pt = gap * size_pt;
            let default_lh = (size_pt * 1.27).max(size_pt + 2.0);
            let line_height_pt = block.format.line_height_pt.unwrap_or(default_lh);
            out.push(ResolvedFontMetric {
                requested_family: family.to_owned(),
                resolved_family: resolution.resolved,
                resolved_sha256: resolution.resolved_sha256,
                status: resolution.status.into(),
                size_pt,
                bold,
                italic,
                ascent_pt,
                descent_pt,
                line_gap_pt,
                line_height_pt,
            });
            Ok(())
        };
    if !block.inline_runs.is_empty() {
        for run in &block.inline_runs {
            push_metric(
                run.format.font_family.as_deref().unwrap_or(base_family),
                run.format.font_size_pt.unwrap_or(base_size),
                run.format.bold.unwrap_or(base_bold),
                run.format.italic.unwrap_or(base_italic),
            )?;
        }
    } else if matches!(
        block.content,
        BlockContent::Paragraph(_)
            | BlockContent::Heading(_)
            | BlockContent::ListItem(_)
            | BlockContent::Note(_)
    ) {
        push_metric(base_family, base_size, base_bold, base_italic)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use docsight_core::{
        DocumentFormat, DocumentMetadata, HeadingBlock, IrVersion, LayoutFlags, ObjectId,
        ParagraphBlock, Section, SectionStart, SourceSpan, TableBlock, TableCell, TrackedChanges,
    };

    #[test]
    fn explains_style_chain_lines_table_sizing_and_explicit_break() -> Result<(), DocsightError> {
        let digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let heading_id = ObjectId::new("h", digest, "/word/document.xml::body/p[1]")?;
        let para_id = ObjectId::new("p", digest, "/word/document.xml::body/p[2]")?;
        let table_id = ObjectId::new("tbl", digest, "/word/document.xml::body/tbl[1]")?;
        let cell1_id = ObjectId::new(
            "cell",
            digest,
            "/word/document.xml::body/tbl[1]/tr[1]/tc[1]",
        )?;
        let cell2_id = ObjectId::new(
            "cell",
            digest,
            "/word/document.xml::body/tbl[1]/tr[1]/tc[2]",
        )?;
        let cell1_p_id = ObjectId::new(
            "p",
            digest,
            "/word/document.xml::body/tbl[1]/tr[1]/tc[1]/p[1]",
        )?;
        let cell2_p_id = ObjectId::new(
            "p",
            digest,
            "/word/document.xml::body/tbl[1]/tr[1]/tc[2]/p[1]",
        )?;
        let document = Document {
            version: IrVersion::current(),
            id: "doc_causality".to_owned(),
            sha256: digest.to_owned(),
            format: DocumentFormat::Docx,
            size_bytes: 100,
            metadata: DocumentMetadata::default(),
            styles: vec![
                Style {
                    id: "Normal".to_owned(),
                    name: Some("Normal".to_owned()),
                    based_on: None,
                    font_family: Some("Arial".to_owned()),
                    font_size_pt: Some(11.0),
                    bold: Some(false),
                    italic: Some(false),
                },
                Style {
                    id: "TitleCustom".to_owned(),
                    name: Some("Title Custom".to_owned()),
                    based_on: Some("Normal".to_owned()),
                    font_family: Some("Times New Roman".to_owned()),
                    font_size_pt: Some(16.0),
                    bold: Some(true),
                    italic: Some(false),
                },
            ],
            sections: vec![Section {
                id: ObjectId::new("sect", digest, "section[1]")?,
                section_index: 1,
                page_width_pt: Some(400.0),
                page_height_pt: Some(600.0),
                margin_top_pt: Some(50.0),
                margin_right_pt: Some(50.0),
                margin_bottom_pt: Some(50.0),
                margin_left_pt: Some(50.0),
                header_text: None,
                footer_text: None,
                start: SectionStart::NextPage,
                title_page: false,
                even_and_odd_headers: false,
                header_distance_pt: Some(24.0),
                footer_distance_pt: Some(24.0),
                columns: 1,
                column_spacing_pt: None,
                column_widths_pt: None,
                column_spacings_pt: None,
                gutter_pt: 0.0,
                page_number_start: None,
                page_number_format: None,
                headers_footers: Vec::new(),
                last_block_id: None,
            }],
            pages: Vec::new(),
            blocks: vec![
                Block {
                    id: heading_id,
                    kind: docsight_core::BlockKind::Heading,
                    page: None,
                    bbox: None,
                    z_index: 0,
                    reading_order: 1,
                    source: SourceSpan::new("/word/document.xml::body/p[1]"),
                    confidence: 1.0,
                    flags: LayoutFlags::default(),
                    format: Default::default(),
                    continuations: Vec::new(),
                    inline_runs: Vec::new(),
                    content: BlockContent::Heading(HeadingBlock {
                        level: 1,
                        text: "Quarterly summary heading".to_owned(),
                        style_id: Some("TitleCustom".to_owned()),
                    }),
                },
                Block {
                    id: para_id,
                    kind: docsight_core::BlockKind::Paragraph,
                    page: None,
                    bbox: None,
                    z_index: 0,
                    reading_order: 2,
                    source: SourceSpan::new("/word/document.xml::body/p[2]"),
                    confidence: 1.0,
                    flags: LayoutFlags {
                        page_break_before: true,
                        ..Default::default()
                    },
                    format: Default::default(),
                    continuations: Vec::new(),
                    inline_runs: Vec::new(),
                    content: BlockContent::Paragraph(ParagraphBlock {
                        text: "A sample paragraph positioned after an explicit page break with enough words to measure line wrapping.".to_owned(),
                        style_id: Some("Normal".to_owned()),
                    }),
                },
                Block {
                    id: table_id,
                    kind: docsight_core::BlockKind::Table,
                    page: None,
                    bbox: None,
                    z_index: 0,
                    reading_order: 3,
                    source: SourceSpan::new("/word/document.xml::body/tbl[1]"),
                    confidence: 1.0,
                    flags: LayoutFlags::default(),
                    format: Default::default(),
                    continuations: Vec::new(),
                    inline_runs: Vec::new(),
                    content: BlockContent::Table(TableBlock {
                        rows: 1,
                        columns: 2,
                        header_rows: 0,
                        cells: vec![
                            TableCell {
                                id: cell1_id,
                                row: 0,
                                column: 0,
                                row_span: 1,
                                column_span: 1,
                                bbox: None,
                                page: None,
                                continuations: Vec::new(),
                                format: Default::default(),
                                text: "Alpha".to_owned(),
                                blocks: vec![Block {
                                    id: cell1_p_id,
                                    kind: docsight_core::BlockKind::Paragraph,
                                    page: None,
                                    bbox: None,
                                    z_index: 0,
                                    reading_order: 1,
                                    source: SourceSpan::new(
                                        "/word/document.xml::body/tbl[1]/tr[1]/tc[1]/p[1]",
                                    ),
                                    confidence: 1.0,
                                    flags: LayoutFlags::default(),
                                    format: Default::default(),
                                    continuations: Vec::new(),
                                    inline_runs: Vec::new(),
                                    content: BlockContent::Paragraph(ParagraphBlock {
                                        text: "Alpha".to_owned(),
                                        style_id: None,
                                    }),
                                }],
                                source: SourceSpan::new("/word/document.xml::body/tbl[1]/tr[1]/tc[1]"),
                            },
                            TableCell {
                                id: cell2_id,
                                row: 0,
                                column: 1,
                                row_span: 1,
                                column_span: 1,
                                bbox: None,
                                page: None,
                                continuations: Vec::new(),
                                format: Default::default(),
                                text: "Beta".to_owned(),
                                blocks: vec![Block {
                                    id: cell2_p_id,
                                    kind: docsight_core::BlockKind::Paragraph,
                                    page: None,
                                    bbox: None,
                                    z_index: 0,
                                    reading_order: 1,
                                    source: SourceSpan::new(
                                        "/word/document.xml::body/tbl[1]/tr[1]/tc[2]/p[1]",
                                    ),
                                    confidence: 1.0,
                                    flags: LayoutFlags::default(),
                                    format: Default::default(),
                                    continuations: Vec::new(),
                                    inline_runs: Vec::new(),
                                    content: BlockContent::Paragraph(ParagraphBlock {
                                        text: "Beta".to_owned(),
                                        style_id: None,
                                    }),
                                }],
                                source: SourceSpan::new("/word/document.xml::body/tbl[1]/tr[1]/tc[2]"),
                            },
                        ],
                        column_widths_pt: Some(vec![200.0, 200.0]),
                        row_heights_pt: Vec::new(),
                        cant_split_rows: Vec::new(),
                        detector: None,
                    }),
                },
            ],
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
        };
        let fonts = FontBook::normalized()?;
        let budget = ResourceBudget::default();

        let heading_info = explain_docx_layout(&document, &fonts, &budget, heading_id.as_str())?
            .ok_or_else(|| DocsightError::ObjectNotFound {
                object: heading_id.as_str().to_owned(),
            })?;
        assert_eq!(heading_info.layout_mode, "docx_flow_pagination");
        assert_eq!(heading_info.style_chain.len(), 2);
        assert_eq!(heading_info.style_chain[0].style_id, "TitleCustom");
        assert_eq!(heading_info.style_chain[1].style_id, "Normal");
        assert_eq!(heading_info.fonts.len(), 1);
        assert_eq!(heading_info.fonts[0].status, FontDoctorStatus::Substitute);
        assert_eq!(
            heading_info.pagination_action,
            PaginationAction::PlacedInFlow
        );

        let para_info = explain_docx_layout(&document, &fonts, &budget, para_id.as_str())?
            .ok_or_else(|| DocsightError::ObjectNotFound {
                object: para_id.as_str().to_owned(),
            })?;
        assert_eq!(
            para_info.pagination_action,
            PaginationAction::ExplicitPageBreak
        );
        assert_eq!(para_info.pages_occupied, vec![2]);
        assert!(
            para_info
                .line_breaks
                .as_ref()
                .is_some_and(|lb| lb.line_count >= 2)
        );

        let table_info = explain_docx_layout(&document, &fonts, &budget, table_id.as_str())?
            .ok_or_else(|| DocsightError::ObjectNotFound {
                object: table_id.as_str().to_owned(),
            })?;
        let sizing = table_info
            .table_sizing
            .ok_or_else(|| DocsightError::BackendFailure {
                backend: "docsight-layout".to_owned(),
                message: "missing table sizing causality".to_owned(),
            })?;
        assert_eq!(sizing.available_width_pt, 300.0);
        assert!((sizing.scale_factor - 0.75).abs() < 0.001);
        assert_eq!(sizing.effective_column_widths_pt, vec![150.0, 150.0]);

        let cell_p_info = explain_docx_layout(&document, &fonts, &budget, cell1_p_id.as_str())?
            .ok_or_else(|| DocsightError::ObjectNotFound {
                object: cell1_p_id.as_str().to_owned(),
            })?;
        let cell_width =
            cell_p_info
                .available_line_width_pt
                .ok_or_else(|| DocsightError::BackendFailure {
                    backend: "docsight-layout".to_owned(),
                    message: "missing cell paragraph line width".to_owned(),
                })?;
        let section_width = cell_p_info
            .section
            .as_ref()
            .map(|sec| sec.content_width_pt)
            .ok_or_else(|| DocsightError::BackendFailure {
                backend: "docsight-layout".to_owned(),
                message: "missing section geometry".to_owned(),
            })?;
        assert!(cell_width < section_width);
        let expected_cell_text_width = 150.0 - 5.4 - 5.4;
        assert!((cell_width - expected_cell_text_width).abs() < 0.001);
        assert!(cell_p_info.line_breaks.as_ref().is_some_and(|lb| {
            lb.lines
                .iter()
                .all(|line| (line.limit_pt - expected_cell_text_width).abs() < 0.001)
        }));
        Ok(())
    }
}
