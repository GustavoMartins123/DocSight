use crate::geometry::SectionGeometry;
use crate::layout::LaidOutPage;
use crate::measure::{EmittedBlock, Measured, emit_atomic, measure_block, measure_block_summary};
use crate::paginate::PageRecord;
use docsight_core::{
    DocsightError, HeaderFooterKind, HeaderFooterVariant, ObjectId, Overlay, OverlayKind, Page,
    Rect, Section, SectionHeaderFooter, SourceSpan,
};
use std::collections::HashMap;
use std::sync::Arc;

const PAGE_PLACEHOLDER: &str = "[PAGE]";
const NUMPAGES_PLACEHOLDER: &str = "[NUMPAGES]";
const SECTIONPAGES_PLACEHOLDER: &str = "[SECTIONPAGES]";

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct HeaderCacheKey {
    section_idx: usize,
    kind: u8,
    variant: u8,
    page_width_bits: u32,
    margin_left_bits: u32,
    margin_right_bits: u32,
}

#[derive(Default)]
pub(crate) struct HeaderFooterCache {
    entries: HashMap<HeaderCacheKey, Arc<EmittedBlock>>,
    pub hits: usize,
    pub misses: usize,
}

impl HeaderFooterCache {
    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.entries.len()
    }
}

fn canonical_f32_bits(value: f32) -> u32 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

fn kind_key(kind: HeaderFooterKind) -> u8 {
    match kind {
        HeaderFooterKind::Header => 0,
        HeaderFooterKind::Footer => 1,
    }
}

fn variant_key(variant: HeaderFooterVariant) -> u8 {
    match variant {
        HeaderFooterVariant::Default => 0,
        HeaderFooterVariant::First => 1,
        HeaderFooterVariant::Even => 2,
    }
}

fn contains_placeholder(text: &str) -> bool {
    text.contains(PAGE_PLACEHOLDER)
        || text.contains(NUMPAGES_PLACEHOLDER)
        || text.contains(SECTIONPAGES_PLACEHOLDER)
}

fn block_has_dynamic_fields(block: &docsight_core::Block) -> bool {
    if block
        .inline_runs
        .iter()
        .any(|run| contains_placeholder(&run.text))
    {
        return true;
    }
    match &block.content {
        docsight_core::BlockContent::Paragraph(paragraph) => contains_placeholder(&paragraph.text),
        docsight_core::BlockContent::Table(table) => table.cells.iter().any(|cell| {
            contains_placeholder(&cell.text) || cell.blocks.iter().any(block_has_dynamic_fields)
        }),
        _ => false,
    }
}

pub(crate) struct HeaderFooterContext<'a> {
    pub sections: &'a [Section],
    pub styles: &'a [docsight_core::Style],
    pub resources: &'a [docsight_core::Resource],
    pub fonts: &'a docsight_fonts::FontBook,
    pub font_table: &'a [docsight_core::FontDeclaration],
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn project_headers_footers_for_page(
    document_digest: &str,
    sections: &[Section],
    record: &PageRecord,
    total_pages: u32,
    section_pages: u32,
    styles: &[docsight_core::Style],
    resources: &[docsight_core::Resource],
    fonts: &docsight_fonts::FontBook,
    font_table: &[docsight_core::FontDeclaration],
    mut doc_page: Option<&mut Page>,
    laid_page: &mut LaidOutPage,
    cache: &mut HeaderFooterCache,
    warnings: &mut Vec<docsight_core::Diagnostic>,
) -> Result<(), DocsightError> {
    let section = &sections[record.section];
    let context = HeaderFooterContext {
        sections,
        styles,
        resources,
        fonts,
        font_table,
    };
    for kind in [HeaderFooterKind::Header, HeaderFooterKind::Footer] {
        let Some(entry) = select_entry(section, record, kind) else {
            continue;
        };
        if kind == HeaderFooterKind::Header && !entry.watermarks.is_empty() {
            project_watermarks(document_digest, record, entry, doc_page.as_deref_mut())?;
        }
        let display = docsight_core::format_ooxml_number(
            record.display_number,
            section.page_number_format.as_deref(),
        )?;
        let text = entry
            .text
            .replace(PAGE_PLACEHOLDER, &display)
            .replace(NUMPAGES_PLACEHOLDER, &total_pages.to_string())
            .replace(SECTIONPAGES_PLACEHOLDER, &section_pages.to_string());
        if text.trim().is_empty() {
            continue;
        }
        project_entry(
            document_digest,
            record,
            entry,
            kind,
            text,
            doc_page.as_deref_mut(),
            laid_page,
            &context,
            total_pages,
            section_pages,
            cache,
            warnings,
        )?;
    }
    Ok(())
}

fn select_entry<'a>(
    section: &'a Section,
    record: &PageRecord,
    kind: HeaderFooterKind,
) -> Option<&'a SectionHeaderFooter> {
    let variant = if section.title_page && record.first_of_section {
        HeaderFooterVariant::First
    } else if section.even_and_odd_headers && record.display_number.is_multiple_of(2) {
        HeaderFooterVariant::Even
    } else {
        HeaderFooterVariant::Default
    };
    section.header_footer(kind, variant)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LayoutHints {
    pub total: u32,
    pub sections: Vec<u32>,
}

#[allow(clippy::too_many_arguments)]
fn entry_height(
    entry: &SectionHeaderFooter,
    record: &PageRecord,
    section: &Section,
    total: u32,
    section_pages: u32,
    styles: &[docsight_core::Style],
    resources: &[docsight_core::Resource],
    fonts: &docsight_fonts::FontBook,
    font_table: &[docsight_core::FontDeclaration],
    cache: &mut HeaderFooterCache,
) -> Result<f32, DocsightError> {
    if entry.blocks.is_empty() && !entry.text.is_empty() {
        return Err(DocsightError::MalformedDocument {
            message: format!(
                "header or footer {} has text without structural blocks",
                entry.part
            ),
        });
    }
    let has_dynamic = entry.blocks.iter().any(block_has_dynamic_fields);
    if !has_dynamic {
        return Ok(entry_layout(
            entry,
            record,
            section,
            total,
            section_pages,
            styles,
            resources,
            fonts,
            font_table,
            cache,
        )?
        .height);
    }
    cache.misses += 1;
    let display = docsight_core::format_ooxml_number(
        record.display_number,
        section.page_number_format.as_deref(),
    )?;
    let total_str = total.to_string();
    let section_pages_str = section_pages.to_string();
    let replace = |text: &str| {
        text.replace(PAGE_PLACEHOLDER, &display)
            .replace(NUMPAGES_PLACEHOLDER, &total_str)
            .replace(SECTIONPAGES_PLACEHOLDER, &section_pages_str)
    };
    let geometry = SectionGeometry {
        columns: 1,
        column_gap: 0.0,
        column_widths: None,
        column_spacings: None,
        ..record.geometry.clone()
    };
    let mut wrap_scratch = crate::font::WrapScratch::default();
    let mut total_height = 0.0_f32;
    for block in &entry.blocks {
        let mut owned = block.clone();
        replace_fields(&mut owned, &replace);
        let summary = measure_block_summary(
            &owned,
            &geometry,
            styles,
            resources,
            fonts,
            font_table,
            &mut wrap_scratch,
        )?;
        let block_height = match summary {
            crate::measure::BlockSummary::Atomic { .. } => {
                emit_atomic(
                    &owned,
                    &geometry,
                    total_height,
                    styles,
                    resources,
                    fonts,
                    font_table,
                )?
                .height
            }
            other => other.full_height(),
        };
        total_height += block_height;
    }
    Ok(total_height)
}

#[allow(clippy::too_many_arguments)]
fn entry_layout(
    entry: &SectionHeaderFooter,
    record: &PageRecord,
    section: &Section,
    total: u32,
    section_pages: u32,
    styles: &[docsight_core::Style],
    resources: &[docsight_core::Resource],
    fonts: &docsight_fonts::FontBook,
    font_table: &[docsight_core::FontDeclaration],
    cache: &mut HeaderFooterCache,
) -> Result<Arc<EmittedBlock>, DocsightError> {
    if entry.blocks.is_empty() && !entry.text.is_empty() {
        return Err(DocsightError::MalformedDocument {
            message: format!(
                "header or footer {} has text without structural blocks",
                entry.part
            ),
        });
    }
    let has_dynamic = entry.blocks.iter().any(block_has_dynamic_fields);
    let key = HeaderCacheKey {
        section_idx: record.section,
        kind: kind_key(entry.kind),
        variant: variant_key(entry.variant),
        page_width_bits: canonical_f32_bits(record.geometry.page_width),
        margin_left_bits: canonical_f32_bits(record.geometry.margin_left),
        margin_right_bits: canonical_f32_bits(record.geometry.margin_right),
    };
    if !has_dynamic && let Some(cached) = cache.entries.get(&key) {
        cache.hits += 1;
        return Ok(Arc::clone(cached));
    }
    cache.misses += 1;

    let display = if has_dynamic {
        docsight_core::format_ooxml_number(
            record.display_number,
            section.page_number_format.as_deref(),
        )?
    } else {
        String::new()
    };
    let total_str = if has_dynamic {
        total.to_string()
    } else {
        String::new()
    };
    let section_pages_str = if has_dynamic {
        section_pages.to_string()
    } else {
        String::new()
    };
    let replace = |text: &str| {
        text.replace(PAGE_PLACEHOLDER, &display)
            .replace(NUMPAGES_PLACEHOLDER, &total_str)
            .replace(SECTIONPAGES_PLACEHOLDER, &section_pages_str)
    };
    let mut output = EmittedBlock {
        height: 0.0,
        runs: Vec::new(),
        borders: Vec::new(),
        images: Vec::new(),
        fills: Vec::new(),
        shapes: Vec::new(),
        projected_shape_blocks: None,
        warnings: Vec::new(),
    };
    let geometry = SectionGeometry {
        columns: 1,
        column_gap: 0.0,
        column_widths: None,
        column_spacings: None,
        ..record.geometry.clone()
    };
    for block in &entry.blocks {
        let mut owned;
        let target_block = if has_dynamic {
            owned = block.clone();
            replace_fields(&mut owned, &replace);
            &owned
        } else {
            block
        };
        let measured = measure_block(
            target_block,
            &geometry,
            styles,
            resources,
            fonts,
            font_table,
        )?;
        let emitted = match measured {
            Measured::Text(text) => EmittedBlock {
                height: text.full_height(),
                runs: text.emit(&(0..text.line_count()), output.height, fonts, font_table)?,
                borders: Vec::new(),
                images: Vec::new(),
                fills: Vec::new(),
                shapes: Vec::new(),
                projected_shape_blocks: None,
                warnings: Vec::new(),
            },
            Measured::Table(table) => {
                let mut emitted = table.emitted;
                emitted.warnings.extend(table.warnings);
                for run in &mut emitted.runs {
                    crate::tables::translate_run(run, 0.0, output.height);
                }
                for border in &mut emitted.borders {
                    border.rect = crate::tables::translate(border.rect, 0.0, output.height)?;
                }
                for fill in &mut emitted.fills {
                    fill.rect = crate::tables::translate(fill.rect, 0.0, output.height)?;
                }
                for image in &mut emitted.images {
                    image.rect = crate::tables::translate(image.rect, 0.0, output.height)?;
                }
                for shape in &mut emitted.shapes {
                    crate::layout::translate_shape(shape, 0.0, output.height)?;
                }
                emitted
            }
            Measured::Atomic { .. } => emit_atomic(
                target_block,
                &geometry,
                output.height,
                styles,
                resources,
                fonts,
                font_table,
            )?,
        };
        output.height += emitted.height;
        output.runs.extend(emitted.runs);
        output.borders.extend(emitted.borders);
        output.images.extend(emitted.images);
        output.fills.extend(emitted.fills);
        output.shapes.extend(emitted.shapes);
        output.warnings.extend(emitted.warnings);
    }
    let output = Arc::new(output);
    if !has_dynamic {
        cache.entries.insert(key, Arc::clone(&output));
    }
    Ok(output)
}

fn replace_fields(block: &mut docsight_core::Block, replace: &impl Fn(&str) -> String) {
    match &mut block.content {
        docsight_core::BlockContent::Paragraph(paragraph) => {
            paragraph.text = replace(&paragraph.text)
        }
        docsight_core::BlockContent::Table(table) => {
            for cell in &mut table.cells {
                cell.text = replace(&cell.text);
                for child in &mut cell.blocks {
                    replace_fields(child, replace);
                }
            }
        }
        docsight_core::BlockContent::Shape(shape) => {
            for child in &mut shape.blocks {
                replace_fields(child, replace);
            }
        }
        _ => {}
    }
    for run in &mut block.inline_runs {
        run.text = replace(&run.text);
    }
}

pub(crate) fn content_geometry(
    section: &Section,
    record: &PageRecord,
    document: &docsight_core::Document,
    fonts: &docsight_fonts::FontBook,
    hints: &LayoutHints,
    cache: &mut HeaderFooterCache,
) -> Result<SectionGeometry, DocsightError> {
    let mut geometry = record.geometry.clone();
    for kind in [HeaderFooterKind::Header, HeaderFooterKind::Footer] {
        if let Some(entry) = select_entry(section, record, kind) {
            let height = entry_height(
                entry,
                record,
                section,
                hints.total,
                hints.sections[record.section],
                &document.styles,
                &document.resources,
                fonts,
                &document.font_table,
                cache,
            )?;
            if kind == HeaderFooterKind::Header {
                geometry.margin_top = geometry.margin_top.max(geometry.header_distance + height);
            } else {
                geometry.margin_bottom = geometry
                    .margin_bottom
                    .max(geometry.footer_distance + height);
            }
        }
    }
    if geometry.content_height() <= 0.0 {
        return Err(DocsightError::MalformedDocument {
            message: format!(
                "headers and footers leave no body area in section {}",
                section.section_index
            ),
        });
    }
    Ok(geometry)
}

#[allow(clippy::too_many_arguments)]
fn project_entry(
    document_digest: &str,
    record: &PageRecord,
    entry: &SectionHeaderFooter,
    kind: HeaderFooterKind,
    text: String,
    doc_page: Option<&mut Page>,
    laid_page: &mut LaidOutPage,
    context: &HeaderFooterContext<'_>,
    total_pages: u32,
    section_pages: u32,
    cache: &mut HeaderFooterCache,
    warnings: &mut Vec<docsight_core::Diagnostic>,
) -> Result<(), DocsightError> {
    let measured = entry_layout(
        entry,
        record,
        &context.sections[record.section],
        total_pages,
        section_pages,
        context.styles,
        context.resources,
        context.fonts,
        context.font_table,
        cache,
    )?;
    let geometry = &record.geometry;
    let height = measured.height;
    let (top, overlay_kind, label) = match kind {
        HeaderFooterKind::Header => (geometry.header_distance, OverlayKind::Header, "header"),
        HeaderFooterKind::Footer => (
            geometry.page_height - geometry.footer_distance - height,
            OverlayKind::Footer,
            "footer",
        ),
    };
    let bbox = Rect::new(
        geometry.margin_left,
        top,
        geometry.margin_left + geometry.full_content_width(),
        top + height,
    )?;
    if top < 0.0 || top + height > geometry.page_height {
        return Err(DocsightError::MalformedDocument {
            message: format!("{label} on page {} extends outside its page", record.number),
        });
    }
    for run in &measured.runs {
        let mut run = run.clone();
        crate::tables::translate_run(&mut run, 0.0, top);
        laid_page.runs.push(run);
    }
    for border in &measured.borders {
        let mut border = border.clone();
        border.rect = crate::tables::translate(border.rect, 0.0, top)?;
        laid_page.borders.push(border);
    }
    for image in &measured.images {
        let mut image = image.clone();
        image.rect = crate::tables::translate(image.rect, 0.0, top)?;
        laid_page.images.push(image);
    }
    for fill in &measured.fills {
        let mut fill = fill.clone();
        fill.rect = crate::tables::translate(fill.rect, 0.0, top)?;
        laid_page.fills.push(fill);
    }
    for shape in &measured.shapes {
        let mut shape = shape.clone();
        crate::layout::translate_shape(&mut shape, 0.0, top)?;
        laid_page.shapes.push(shape);
    }
    for warning in &measured.warnings {
        let mut warning = warning.clone();
        if warning.page.is_none() {
            warning.page = Some(record.number);
        }
        warnings.push(warning);
    }
    if let Some(doc_page) = doc_page {
        doc_page.overlays.push(Overlay {
            id: ObjectId::new(
                if kind == HeaderFooterKind::Header {
                    "hdr"
                } else {
                    "ftr"
                },
                document_digest,
                &format!("page[{}]/{label}", record.number),
            )?,
            kind: overlay_kind,
            page: record.number,
            bbox: Some(bbox),
            text,
            source: SourceSpan::new(entry.part.clone()),
            subtype: None,
            author: None,
            subject: None,
            modified: None,
            in_reply_to: None,
            quad_points: Vec::new(),
            confidence: None,
        });
    }
    Ok(())
}

fn project_watermarks(
    document_digest: &str,
    record: &PageRecord,
    entry: &SectionHeaderFooter,
    doc_page: Option<&mut Page>,
) -> Result<(), DocsightError> {
    let Some(doc_page) = doc_page else {
        return Ok(());
    };
    let geometry = &record.geometry;
    let page_w = geometry.page_width.max(1.0);
    let page_h = geometry.page_height.max(1.0);
    for (index, watermark) in entry.watermarks.iter().enumerate() {
        let bbox = watermark_bbox(geometry, page_w, page_h, watermark)?;
        doc_page.overlays.push(Overlay {
            id: ObjectId::new(
                "wmk",
                document_digest,
                &format!("page[{}]/watermark[{index}]", record.number),
            )?,
            kind: OverlayKind::Watermark,
            page: record.number,
            bbox: Some(bbox),
            text: watermark.text.clone(),
            source: SourceSpan::new(entry.part.clone()),
            subtype: Some(watermark.subtype.clone()),
            author: None,
            subject: None,
            modified: None,
            in_reply_to: None,
            quad_points: Vec::new(),
            confidence: Some(watermark.confidence.clamp(0.0, 1.0)),
        });
    }
    Ok(())
}

fn watermark_bbox(
    geometry: &SectionGeometry,
    page_w: f32,
    page_h: f32,
    watermark: &docsight_core::HeaderWatermark,
) -> Result<Rect, DocsightError> {
    if let (Some(w), Some(h)) = (watermark.width_pt, watermark.height_pt)
        && w.is_finite()
        && h.is_finite()
        && w > 0.0
        && h > 0.0
    {
        let rad = watermark
            .rotation_deg
            .filter(|deg| deg.is_finite())
            .unwrap_or(0.0)
            .to_radians();
        let cos_a = rad.cos().abs();
        let sin_a = rad.sin().abs();
        let rot_w = w * cos_a + h * sin_a;
        let rot_h = w * sin_a + h * cos_a;
        let cx = page_w * 0.5;
        let cy = page_h * 0.5;
        let x0 = (cx - rot_w * 0.5).clamp(0.0, page_w);
        let y0 = (cy - rot_h * 0.5).clamp(0.0, page_h);
        let x1 = (cx + rot_w * 0.5).clamp(0.0, page_w);
        let y1 = (cy + rot_h * 0.5).clamp(0.0, page_h);
        if x1 > x0 && y1 > y0 {
            return Rect::new(x0, y0, x1, y1);
        }
    }
    let x0 = geometry.margin_left.clamp(0.0, page_w);
    let y0 = geometry.margin_top.clamp(0.0, page_h);
    let x1 = (page_w - geometry.margin_right).clamp(0.0, page_w);
    let y1 = (page_h - geometry.margin_bottom).clamp(0.0, page_h);
    if x1 > x0 && y1 > y0 {
        Rect::new(x0, y0, x1, y1)
    } else {
        Rect::new(0.0, 0.0, page_w, page_h)
    }
}
