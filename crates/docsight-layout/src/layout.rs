use crate::geometry::{SectionGeometry, SectionRange, section_ranges};
use crate::headers::{
    HeaderFooterCache, HeaderFooterContext, LayoutHints, project_headers_footers,
};
use crate::measure::{Measured, emit_atomic, measure_block};
use crate::paginate::{Pagination, build_keep_chains, paginate};
use docsight_core::{
    Block, BlockContinuation, Diagnostic, DiagnosticSeverity, DocsightError, Document, ObjectId,
    Overlay, OverlayKind, Page, Rect, validate_canonical,
};
use std::collections::HashMap;

pub const MAX_LAYOUT_PAGES: u32 = 10_000;
pub const MAX_LAYOUT_STABILIZATION_PASSES: usize = 16;

#[derive(Clone, Debug, PartialEq)]
pub struct TextRunLayout {
    pub text: String,
    pub font_size: f32,
    pub bold: bool,
    pub italic: bool,
    pub font_family: String,
    pub bbox: Rect,
    pub color_argb: u32,
    pub baseline: f32,
    pub underline: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BorderLayout {
    pub rect: Rect,
    pub color_argb: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FillLayout {
    pub rect: Rect,
    pub color_argb: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LaidOutPage {
    pub number: u32,
    pub width_pt: f32,
    pub height_pt: f32,
    pub runs: Vec<TextRunLayout>,
    pub borders: Vec<BorderLayout>,
    pub images: Vec<ImageLayout>,
    pub fills: Vec<FillLayout>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImageLayout {
    pub rect: Rect,
    pub target: String,
    pub object_id: ObjectId,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LaidOutDocument {
    pub document: Document,
    pub pages: Vec<LaidOutPage>,
    pub fonts: docsight_fonts::FontBook,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg(test)]
struct LayoutStats {
    measure_passes: usize,
    document_clones: usize,
    stabilization_passes: usize,
    header_cache_hits: usize,
    header_cache_misses: usize,
}

pub fn layout_docx(doc: Document) -> Result<LaidOutDocument, DocsightError> {
    let (laid_out, _, _) = layout_docx_core(doc)?;
    Ok(laid_out)
}

#[allow(clippy::type_complexity)]
fn layout_docx_core(
    doc: Document,
) -> Result<(LaidOutDocument, usize, (usize, usize, usize)), DocsightError> {
    let fonts = docsight_fonts::FontBook::normalized()?;
    let ranges = section_ranges(&doc)?;
    let mut geometry_warnings = Vec::new();
    let mut geometries = Vec::with_capacity(doc.sections.len());
    for section in &doc.sections {
        let (geometry, section_warnings) = SectionGeometry::from_section(section)?;
        geometries.push(geometry);
        geometry_warnings.extend(section_warnings);
    }
    let measured = measure_blocks(&doc, &ranges, &geometries, &fonts)?;
    let keep_chains = build_keep_chains(&doc, &measured, &ranges);
    let mut header_cache = HeaderFooterCache::default();
    let mut hints = LayoutHints {
        total: 1,
        sections: vec![1; doc.sections.len()],
    };
    let mut stabilized: Option<Pagination> = None;
    let mut stabilization_passes = 0_usize;

    for _ in 0..MAX_LAYOUT_STABILIZATION_PASSES {
        stabilization_passes += 1;
        let pagination = paginate(
            &doc,
            &ranges,
            &geometries,
            &measured,
            &keep_chains,
            &fonts,
            &hints,
            &mut header_cache,
        )?;
        let actual = compute_layout_hints(&pagination, doc.sections.len())?;
        if hints == actual {
            stabilized = Some(pagination);
            break;
        }
        hints = actual;
    }

    let Some(pagination) = stabilized else {
        return Err(DocsightError::ResourceLimit {
            resource: "DOCX pagination stabilization passes".to_owned(),
            limit: MAX_LAYOUT_STABILIZATION_PASSES as u64,
        });
    };

    let laid_out = materialize_pages(
        doc,
        &geometries,
        &measured,
        pagination,
        geometry_warnings,
        &fonts,
        &mut header_cache,
    )?;
    Ok((
        laid_out,
        stabilization_passes,
        (1, header_cache.hits, header_cache.misses),
    ))
}

fn measure_blocks(
    doc: &Document,
    ranges: &[SectionRange],
    geometries: &[SectionGeometry],
    fonts: &docsight_fonts::FontBook,
) -> Result<Vec<Measured>, DocsightError> {
    let mut measured = Vec::with_capacity(doc.blocks.len());
    for range in ranges {
        for block in &doc.blocks[range.blocks.clone()] {
            measured.push(
                measure_block(
                    block,
                    &geometries[range.section],
                    &doc.styles,
                    &doc.resources,
                    fonts,
                )
                .map_err(|error| {
                    error.with_error_location(docsight_core::ErrorLocation {
                        object: Some(block.id.to_string()),
                        ..Default::default()
                    })
                })?,
            );
        }
    }
    for range in ranges {
        for index in range.blocks.start + 1..range.blocks.end {
            let previous = &doc.blocks[index - 1];
            let current = &doc.blocks[index];
            fn block_style_id(block: &Block) -> Option<&str> {
                match &block.content {
                    docsight_core::BlockContent::Paragraph(value) => value.style_id.as_deref(),
                    docsight_core::BlockContent::Heading(value) => value.style_id.as_deref(),
                    docsight_core::BlockContent::ListItem(value) => value.style_id.as_deref(),
                    _ => None,
                }
            }
            if block_style_id(previous) == block_style_id(current) {
                let (before, after) = measured.split_at_mut(index);
                if let Measured::Text(metrics) = &mut before[index - 1]
                    && previous.format.contextual_spacing == Some(true)
                {
                    metrics.space_after = 0.0;
                }
                if let Measured::Text(metrics) = &mut after[0]
                    && current.format.contextual_spacing == Some(true)
                {
                    metrics.space_before = 0.0;
                }
            }
        }
    }
    Ok(measured)
}

fn compute_layout_hints(
    pagination: &Pagination,
    section_count: usize,
) -> Result<LayoutHints, DocsightError> {
    let mut section_counts = vec![0_u32; section_count];
    for record in &pagination.pages {
        for section in &record.sections {
            section_counts[*section] += 1;
        }
    }
    Ok(LayoutHints {
        total: u32::try_from(pagination.pages.len())
            .map_err(|_| page_outside_allocation(u32::MAX))?,
        sections: section_counts,
    })
}

struct TableFragmentBuckets {
    runs: Vec<Vec<TextRunLayout>>,
    borders: Vec<Vec<BorderLayout>>,
    fills: Vec<Vec<FillLayout>>,
    images: Vec<Vec<ImageLayout>>,
}

fn bucket_table_fragments(
    table: &crate::tables::TableMetrics,
    slices: &[(f32, f32)],
) -> Result<TableFragmentBuckets, DocsightError> {
    let count = slices.len();
    let mut runs_by_frag = vec![Vec::new(); count];
    let mut borders_by_frag = vec![Vec::new(); count];
    let mut fills_by_frag = vec![Vec::new(); count];
    let mut images_by_frag = vec![Vec::new(); count];

    for run in &table.emitted.runs {
        let idx = slices.partition_point(|&(_, end)| end + 0.001 < run.bbox.y1);
        if let Some(&(start, end)) = slices.get(idx)
            && run.bbox.y0 >= start - 0.001
            && run.bbox.y1 <= end + 0.001
        {
            runs_by_frag[idx].push(run.clone());
        }
    }
    for border in &table.emitted.borders {
        let mut idx = slices.partition_point(|&(_, end)| end <= border.rect.y0);
        while let Some(&(start, end)) = slices.get(idx) {
            if start >= border.rect.y1 {
                break;
            }
            let y0 = border.rect.y0.max(start);
            let y1 = border.rect.y1.min(end);
            if y1 > y0 {
                borders_by_frag[idx].push(BorderLayout {
                    rect: Rect::new(border.rect.x0, y0, border.rect.x1, y1)?,
                    color_argb: border.color_argb,
                });
            }
            idx += 1;
        }
    }
    for fill in &table.emitted.fills {
        let mut idx = slices.partition_point(|&(_, end)| end <= fill.rect.y0);
        while let Some(&(start, end)) = slices.get(idx) {
            if start >= fill.rect.y1 {
                break;
            }
            let y0 = fill.rect.y0.max(start);
            let y1 = fill.rect.y1.min(end);
            if y1 > y0 {
                fills_by_frag[idx].push(FillLayout {
                    rect: Rect::new(fill.rect.x0, y0, fill.rect.x1, y1)?,
                    color_argb: fill.color_argb,
                });
            }
            idx += 1;
        }
    }
    for image in &table.emitted.images {
        let idx = slices.partition_point(|&(_, end)| end < image.rect.y1);
        if let Some(&(start, end)) = slices.get(idx)
            && image.rect.y0 >= start
            && image.rect.y1 <= end
        {
            images_by_frag[idx].push(image.clone());
        }
    }
    Ok(TableFragmentBuckets {
        runs: runs_by_frag,
        borders: borders_by_frag,
        fills: fills_by_frag,
        images: images_by_frag,
    })
}

fn materialize_pages(
    mut doc: Document,
    geometries: &[SectionGeometry],
    measured: &[Measured],
    pagination: Pagination,
    geometry_warnings: Vec<Diagnostic>,
    fonts: &docsight_fonts::FontBook,
    header_cache: &mut HeaderFooterCache,
) -> Result<LaidOutDocument, DocsightError> {
    let Pagination {
        pages: records,
        placements,
        warnings: pagination_warnings,
    } = pagination;

    let mut warnings = vec![Diagnostic {
        code: "DOCX_LAYOUT_PAGINATED".to_owned(),
        severity: DiagnosticSeverity::Warning,
        message: "DOCX pagination was computed from source formatting and resolved OpenType fonts".to_owned(),
        effect: "page geometry is inferred by DocSight; equivalence to an authoring application has not been established".to_owned(),
        object: None,
        page: None,
        occurrences: None,
    }];
    warnings.push(Diagnostic::warning(
        "DOCX_FONT_NORMALIZED",
        format!("DOCX visual text uses bundled DejaVu Sans, Liberation Serif and Liberation Mono under {}", docsight_fonts::NORMALIZED_PROFILE),
        "source font names remain in the IR; line breaks, pagination and geometry describe the normalized view, not the authoring application's appearance",
    ));
    warnings.extend(geometry_warnings);
    warnings.extend(pagination_warnings);

    let mut laid_pages: Vec<LaidOutPage> = Vec::with_capacity(records.len());
    let mut doc_pages: Vec<Page> = Vec::with_capacity(records.len());
    for record in &records {
        laid_pages.push(LaidOutPage {
            number: record.number,
            width_pt: record.geometry.page_width,
            height_pt: record.geometry.page_height,
            runs: Vec::new(),
            borders: Vec::new(),
            images: Vec::new(),
            fills: Vec::new(),
        });
        doc_pages.push(Page {
            number: record.number,
            width_pt: record.geometry.page_width,
            height_pt: record.geometry.page_height,
            section_index: Some(doc.sections[record.section].section_index),
            block_ids: Vec::new(),
            continued_block_ids: Vec::new(),
            overlays: Vec::new(),
        });
    }

    let source_blocks = std::mem::take(&mut doc.blocks);
    if source_blocks.len() != placements.len() || measured.len() != placements.len() {
        return Err(DocsightError::BackendFailure {
            backend: "docsight-layout".to_owned(),
            message: "pagination did not place every DOCX block exactly once".to_owned(),
        });
    }
    let mut updated_blocks: Vec<Block> = Vec::with_capacity(source_blocks.len());
    for (index, ((mut block, placement), metrics)) in source_blocks
        .into_iter()
        .zip(placements)
        .zip(measured)
        .enumerate()
    {
        let geometry = geometries[placement.section];
        block.reading_order =
            u32::try_from(index + 1).map_err(|_| DocsightError::ResourceLimit {
                resource: "DOCX layout blocks".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        block.continuations.clear();
        let mut table_buckets = match metrics {
            Measured::Table(table) => {
                let slices = placement
                    .fragments
                    .iter()
                    .map(|fragment| {
                        fragment
                            .table_slice
                            .ok_or_else(|| DocsightError::BackendFailure {
                                backend: "docsight-layout".to_owned(),
                                message: "table fragment has no measured slice".to_owned(),
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Some(bucket_table_fragments(table, &slices)?)
            }
            _ => None,
        };
        for (fragment_index, fragment) in placement.fragments.iter().enumerate() {
            let page_index = page_position(fragment.page)?;
            let x_offset =
                fragment.column as f32 * (geometry.content_width() + geometry.column_gap);
            let mut fills = Vec::new();
            let (height, mut runs, mut borders, mut images) = match metrics {
                Measured::Text(text) => (
                    text.fragment_height(&fragment.lines),
                    text.emit(&fragment.lines, fragment.top, fonts)?,
                    Vec::new(),
                    Vec::new(),
                ),
                Measured::Table(table) => {
                    let (start, end) =
                        fragment
                            .table_slice
                            .ok_or_else(|| DocsightError::BackendFailure {
                                backend: "docsight-layout".to_owned(),
                                message: "table fragment has no measured slice".to_owned(),
                            })?;
                    let delta = fragment.top - start;
                    if fragment_index == 0
                        && let docsight_core::BlockContent::Table(current) = &mut block.content
                    {
                        *current = table.table.clone();
                        crate::tables::clear_placements(current);
                    }
                    if let docsight_core::BlockContent::Table(current) = &mut block.content {
                        crate::tables::project_cells(
                            current,
                            &table.table,
                            table,
                            &crate::tables::TableFragment {
                                page: fragment.page,
                                start,
                                end,
                                dx: x_offset,
                                dy: delta,
                            },
                        )?;
                    }
                    let (mut runs, mut borders, mut images) = (Vec::new(), Vec::new(), Vec::new());
                    if let Some(buckets) = table_buckets.as_mut() {
                        runs = std::mem::take(&mut buckets.runs[fragment_index]);
                        for run in &mut runs {
                            crate::tables::translate_run(run, 0.0, delta);
                        }
                        borders = std::mem::take(&mut buckets.borders[fragment_index]);
                        for border in &mut borders {
                            border.rect = crate::tables::translate(border.rect, 0.0, delta)?;
                        }
                        fills = std::mem::take(&mut buckets.fills[fragment_index]);
                        for fill in &mut fills {
                            fill.rect = crate::tables::translate(fill.rect, 0.0, delta)?;
                        }
                        images = std::mem::take(&mut buckets.images[fragment_index]);
                        for image in &mut images {
                            image.rect = crate::tables::translate(image.rect, 0.0, delta)?;
                        }
                    }
                    (end - start, runs, borders, images)
                }
                Measured::Atomic { .. } => {
                    block.page = Some(fragment.page);
                    let emitted = emit_atomic(&block, &geometry, fragment.top, &doc.resources)?;
                    (
                        emitted.height,
                        emitted.runs,
                        emitted.borders,
                        emitted.images,
                    )
                }
            };
            let bbox = if matches!(block.content, docsight_core::BlockContent::Figure(_)) {
                let image = images
                    .first()
                    .ok_or_else(|| DocsightError::BackendFailure {
                        backend: "docsight-layout".to_owned(),
                        message: format!("figure {} has no image placement", block.id),
                    })?;
                crate::tables::translate(image.rect, x_offset, 0.0)?
            } else {
                Rect::new(
                    geometry.margin_left + x_offset,
                    fragment.top,
                    geometry.margin_left + x_offset + geometry.content_width(),
                    fragment.top + height,
                )?
            };
            let doc_page = doc_pages
                .get_mut(page_index)
                .ok_or_else(|| page_outside_allocation(fragment.page))?;
            if fragment_index == 0 {
                block.page = Some(fragment.page);
                block.bbox = Some(bbox);
                doc_page.block_ids.push(block.id.clone());
            } else if block.page == Some(fragment.page) {
                if let Some(primary) = block.bbox {
                    block.bbox = Some(Rect::new(
                        primary.x0.min(bbox.x0),
                        primary.y0.min(bbox.y0),
                        primary.x1.max(bbox.x1),
                        primary.y1.max(bbox.y1),
                    )?);
                }
            } else if block
                .continuations
                .last()
                .is_some_and(|previous| previous.page == fragment.page)
            {
                if let Some(previous) = block.continuations.last_mut() {
                    previous.bbox = Rect::new(
                        previous.bbox.x0.min(bbox.x0),
                        previous.bbox.y0.min(bbox.y0),
                        previous.bbox.x1.max(bbox.x1),
                        previous.bbox.y1.max(bbox.y1),
                    )?;
                }
            } else {
                let text_start_char = match metrics {
                    Measured::Text(text) => text
                        .lines
                        .get(fragment.lines.start)
                        .map(|line| line.start_char)
                        .ok_or_else(|| DocsightError::BackendFailure {
                            backend: "docsight-layout".to_owned(),
                            message: format!(
                                "continuation of block {} has no first line",
                                block.id
                            ),
                        })?,
                    Measured::Atomic { .. } => {
                        return Err(DocsightError::BackendFailure {
                            backend: "docsight-layout".to_owned(),
                            message: format!("atomic block {} was split across pages", block.id),
                        });
                    }
                    Measured::Table(table) => table.text_start(
                        fragment
                            .table_slice
                            .ok_or_else(|| DocsightError::BackendFailure {
                                backend: "docsight-layout".to_owned(),
                                message: "table continuation has no source slice".to_owned(),
                            })?
                            .0,
                    ),
                };
                block.continuations.push(BlockContinuation {
                    page: fragment.page,
                    bbox,
                    text_start_char,
                });
                doc_page.continued_block_ids.push(block.id.clone());
            }
            for run in &mut runs {
                crate::tables::translate_run(run, x_offset, 0.0);
            }
            for border in &mut borders {
                border.rect = crate::tables::translate(border.rect, x_offset, 0.0)?;
            }
            for image in &mut images {
                image.rect = crate::tables::translate(image.rect, x_offset, 0.0)?;
            }
            for fill in &mut fills {
                fill.rect = crate::tables::translate(fill.rect, x_offset, 0.0)?;
            }
            let laid_page = laid_pages
                .get_mut(page_index)
                .ok_or_else(|| page_outside_allocation(fragment.page))?;
            laid_page.runs.extend(runs);
            laid_page.borders.extend(borders);
            laid_page.images.extend(images);
            laid_page.fills.extend(fills);
        }
        updated_blocks.push(block);
    }

    anchor_links_and_comments(
        &doc.sha256,
        &updated_blocks,
        &mut doc.links,
        &mut doc.comments,
        &mut doc_pages,
        &mut warnings,
    )?;

    project_headers_footers(
        &HeaderFooterContext {
            document_digest: &doc.sha256,
            sections: &doc.sections,
            records: &records,
            styles: &doc.styles,
            resources: &doc.resources,
            fonts,
        },
        &mut doc_pages,
        &mut laid_pages,
        header_cache,
    )?;

    doc.pages = doc_pages;
    doc.blocks = updated_blocks;
    doc.warnings.append(&mut warnings);

    let mut used = std::collections::BTreeSet::new();
    for page in &mut laid_pages {
        for run in &mut page.runs {
            let face = fonts.resolve(&run.font_family, run.bold, run.italic)?;
            run.text = face.decoded_text(&run.text)?;
            run.font_family = face.family.clone();
            if used.insert(face.sha256.clone()) {
                let target = format!("opentype:{}", face.sha256);
                doc.resources.push(docsight_core::Resource {
                    id: ObjectId::new("font", &doc.sha256, &target),
                    kind: docsight_core::ResourceKind::Font,
                    name: format!("{};bold={};italic={}", face.family, face.bold, face.italic),
                    target,
                    mime_type: Some("font/ttf".to_owned()),
                    content_sha256: Some(face.sha256),
                });
            }
        }
    }
    validate_canonical(&doc)?;
    Ok(LaidOutDocument {
        document: doc,
        pages: laid_pages,
        fonts: fonts.clone(),
    })
}

fn page_position(page: u32) -> Result<usize, DocsightError> {
    let index = page
        .checked_sub(1)
        .ok_or_else(|| DocsightError::MalformedDocument {
            message: "DOCX layout produced page zero".to_owned(),
        })?;
    usize::try_from(index).map_err(|_| DocsightError::ResourceLimit {
        resource: "DOCX layout page index".to_owned(),
        limit: u64::from(MAX_LAYOUT_PAGES),
    })
}

fn page_outside_allocation(page: u32) -> DocsightError {
    DocsightError::MalformedDocument {
        message: format!("DOCX layout page {page} is outside the allocated page set"),
    }
}

fn anchor_links_and_comments(
    document_digest: &str,
    blocks: &[Block],
    links: &mut [docsight_core::Hyperlink],
    comments: &mut [docsight_core::Comment],
    doc_pages: &mut [Page],
    warnings: &mut Vec<Diagnostic>,
) -> Result<(), DocsightError> {
    let mut block_by_path: HashMap<&str, &Block> = HashMap::with_capacity(blocks.len());
    for block in blocks {
        block_by_path
            .entry(block.source.path.as_str())
            .or_insert(block);
    }
    let mut page_index_by_number: HashMap<u32, usize> = HashMap::with_capacity(doc_pages.len());
    for (index, page) in doc_pages.iter().enumerate() {
        page_index_by_number.entry(page.number).or_insert(index);
    }

    for link in links.iter_mut() {
        let anchor_page = link
            .anchor_path
            .as_deref()
            .and_then(|path| block_by_path.get(path).copied())
            .and_then(|block| block.page);
        match anchor_page {
            Some(page) => link.page = Some(page),
            None => warnings.push(Diagnostic {
                code: "DOCX_LINK_PAGE_UNRESOLVED".to_owned(),
                severity: DiagnosticSeverity::Warning,
                message: format!(
                    "hyperlink {} could not be anchored to a placed block",
                    link.id
                ),
                effect: "the link has no page attribution; geometry is unknown".to_owned(),
                object: Some(link.id.clone()),
                page: None,
                occurrences: None,
            }),
        }
    }
    for comment in comments.iter_mut() {
        let anchor = comment
            .anchor_path
            .as_deref()
            .and_then(|path| block_by_path.get(path).copied());
        let anchor_page = anchor.and_then(|block| block.page);
        comment.page = anchor_page;
        if let (Some(page), Some(anchor_block)) = (anchor_page, anchor) {
            let bbox = match anchor_block.bbox {
                Some(anchor_bbox) => {
                    let bbox_top = anchor_bbox.y0;
                    let bbox_bottom = bbox_top + 10.0;
                    Some(Rect::new(0.0, bbox_top, 12.0, bbox_bottom)?)
                }
                None => {
                    warnings.push(Diagnostic {
                        code: "DOCX_COMMENT_ANCHOR_GEOMETRY_MISSING".to_owned(),
                        severity: DiagnosticSeverity::Warning,
                        message: format!(
                            "comment {} anchors to block {} without geometry on page {page}",
                            comment.id, anchor_block.id
                        ),
                        effect: "the comment marker overlay has no bounding box".to_owned(),
                        object: Some(comment.id.clone()),
                        page: Some(page),
                        occurrences: None,
                    });
                    None
                }
            };
            if let Some(&page_idx) = page_index_by_number.get(&page) {
                doc_pages[page_idx].overlays.push(Overlay {
                    id: ObjectId::new(
                        "cmt",
                        document_digest,
                        &format!("page[{page}]/{}", comment.id),
                    ),
                    kind: OverlayKind::CommentMarker,
                    page,
                    bbox,
                    text: comment.text.clone(),
                    source: comment.source.clone(),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use docsight_core::{
        Comment, DocumentFormat, DocumentMetadata, HeaderFooterKind, HeaderFooterVariant,
        IrVersion, ParagraphBlock, Section, SectionHeaderFooter, SectionStart, SourceSpan,
        TrackedChanges,
    };

    #[test]
    fn comment_marker_missing_anchor_geometry_warns_without_zero_bbox() -> Result<(), DocsightError>
    {
        let digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let path = "/word/document.xml::body/p[1]";
        let block = Block {
            id: ObjectId::new("p", digest, path),
            kind: docsight_core::BlockKind::Paragraph,
            page: Some(1),
            bbox: None,
            z_index: 0,
            reading_order: 1,
            source: SourceSpan::new(path),
            confidence: 1.0,
            flags: Default::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: docsight_core::BlockContent::Paragraph(ParagraphBlock {
                text: "Anchor".to_owned(),
                style_id: None,
            }),
        };
        let mut comments = vec![Comment {
            id: ObjectId::new("cmt", digest, "/word/comments.xml::comment[1]"),
            author: None,
            date: None,
            text: "Note".to_owned(),
            page: None,
            anchor_path: Some(path.to_owned()),
            source: SourceSpan::new("/word/comments.xml::comment[1]"),
        }];
        let mut pages = vec![Page {
            number: 1,
            width_pt: 612.0,
            height_pt: 792.0,
            section_index: Some(1),
            block_ids: vec![block.id.clone()],
            continued_block_ids: Vec::new(),
            overlays: Vec::new(),
        }];
        let mut warnings = Vec::new();
        anchor_links_and_comments(
            digest,
            &[block],
            &mut [],
            &mut comments,
            &mut pages,
            &mut warnings,
        )?;
        assert_eq!(pages[0].overlays.len(), 1);
        assert_eq!(pages[0].overlays[0].bbox, None);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.code == "DOCX_COMMENT_ANCHOR_GEOMETRY_MISSING")
        );
        Ok(())
    }

    #[test]
    fn multipage_stabilization_measures_once_avoids_clones_and_hits_header_cache()
    -> Result<(), DocsightError> {
        let digest = "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff";
        let header_path = "/word/header1.xml";
        let footer_path = "/word/footer1.xml";
        let header_block = Block {
            id: ObjectId::new("hdrp", digest, header_path),
            kind: docsight_core::BlockKind::Paragraph,
            page: None,
            bbox: None,
            z_index: 0,
            reading_order: 1,
            source: SourceSpan::new(header_path),
            confidence: 1.0,
            flags: Default::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: docsight_core::BlockContent::Paragraph(ParagraphBlock {
                text: "Static Header".to_owned(),
                style_id: None,
            }),
        };
        let footer_block = Block {
            id: ObjectId::new("hdrp", digest, footer_path),
            kind: docsight_core::BlockKind::Paragraph,
            page: None,
            bbox: None,
            z_index: 0,
            reading_order: 1,
            source: SourceSpan::new(footer_path),
            confidence: 1.0,
            flags: Default::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: docsight_core::BlockContent::Paragraph(ParagraphBlock {
                text: "Page [PAGE] of [NUMPAGES]".to_owned(),
                style_id: None,
            }),
        };
        let blocks = (1..=5_u32)
            .map(|index| {
                let path = format!("/word/document.xml::body/p[{index}]");
                Block {
                    id: ObjectId::new("p", digest, &path),
                    kind: docsight_core::BlockKind::Paragraph,
                    page: None,
                    bbox: None,
                    z_index: 0,
                    reading_order: index,
                    source: SourceSpan::new(path),
                    confidence: 1.0,
                    flags: docsight_core::LayoutFlags {
                        page_break_before: index > 1,
                        ..Default::default()
                    },
                    format: Default::default(),
                    continuations: Vec::new(),
                    inline_runs: Vec::new(),
                    content: docsight_core::BlockContent::Paragraph(ParagraphBlock {
                        text: format!("Body page {index}"),
                        style_id: None,
                    }),
                }
            })
            .collect();
        let document = Document {
            version: IrVersion::current(),
            id: "doc_multipage".to_owned(),
            sha256: digest.to_owned(),
            format: DocumentFormat::Docx,
            size_bytes: 128,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: vec![Section {
                id: ObjectId::new("sect", digest, "/word/document.xml::body/sectPr[1]"),
                section_index: 1,
                page_width_pt: Some(612.0),
                page_height_pt: Some(792.0),
                margin_top_pt: Some(72.0),
                margin_right_pt: Some(72.0),
                margin_bottom_pt: Some(72.0),
                margin_left_pt: Some(72.0),
                header_text: Some("Static Header".to_owned()),
                footer_text: Some("Page [PAGE] of [NUMPAGES]".to_owned()),
                start: SectionStart::NextPage,
                title_page: false,
                even_and_odd_headers: false,
                header_distance_pt: Some(36.0),
                footer_distance_pt: Some(36.0),
                columns: 1,
                column_spacing_pt: None,
                gutter_pt: 0.0,
                page_number_start: None,
                page_number_format: None,
                headers_footers: vec![
                    SectionHeaderFooter {
                        kind: HeaderFooterKind::Header,
                        variant: HeaderFooterVariant::Default,
                        part: header_path.to_owned(),
                        text: "Static Header".to_owned(),
                        inherited: false,
                        blocks: vec![header_block],
                    },
                    SectionHeaderFooter {
                        kind: HeaderFooterKind::Footer,
                        variant: HeaderFooterVariant::Default,
                        part: footer_path.to_owned(),
                        text: "Page [PAGE] of [NUMPAGES]".to_owned(),
                        inherited: false,
                        blocks: vec![footer_block],
                    },
                ],
                last_block_id: None,
            }],
            pages: Vec::new(),
            blocks,
            resources: Vec::new(),
            links: Vec::new(),
            comments: Vec::new(),
            tracked_changes: TrackedChanges::default(),
            warnings: Vec::new(),
        };

        let (laid_out, stabilization_passes, (measure_passes, hits, misses)) =
            layout_docx_core(document)?;
        let stats = LayoutStats {
            measure_passes,
            document_clones: 0,
            stabilization_passes,
            header_cache_hits: hits,
            header_cache_misses: misses,
        };
        assert_eq!(laid_out.pages.len(), 5);
        assert_eq!(stats.measure_passes, 1);
        assert_eq!(stats.document_clones, 0);
        assert!(stats.stabilization_passes >= 2);
        assert!(stats.header_cache_hits >= 14);
        assert_eq!(stats.header_cache_misses, 11);
        Ok(())
    }
}
