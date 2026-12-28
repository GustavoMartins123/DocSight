use crate::geometry::{SectionGeometry, SectionRange, section_ranges};
use crate::headers::{HeaderFooterCache, LayoutHints, project_headers_footers_for_page};
use crate::measure::{BlockSummary, Measured, emit_atomic, measure_block, measure_block_summary};
use crate::paginate::{ContextualSpacing, PageBreakPlan, build_keep_chains, paginate};
use docsight_core::{
    Block, BlockContinuation, Diagnostic, DiagnosticSeverity, DocsightError, Document, ObjectId,
    Overlay, OverlayKind, Page, Rect, validate_canonical,
};
use std::collections::{BTreeSet, HashMap};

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
    pub strike: Option<Rect>,
    pub highlight_argb: Option<u32>,
    pub rtl: bool,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShapeGeometryKind {
    Line,
    Rect,
    RoundRect,
    Ellipse,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShapeLayout {
    pub kind: ShapeGeometryKind,
    pub rect: Rect,
    pub line_points: Option<(f32, f32, f32, f32)>,
    pub fill_argb: Option<u32>,
    pub stroke_argb: Option<u32>,
    pub stroke_width_pt: f32,
    pub corner_radius_pt: f32,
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
    pub shapes: Vec<ShapeLayout>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImageLayout {
    pub rect: Rect,
    pub target: String,
    pub object_id: ObjectId,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LaidOutDocument {
    pub document: std::sync::Arc<Document>,
    pub pages: Vec<LaidOutPage>,
    pub fonts: docsight_fonts::FontBook,
}

struct ActiveTableState {
    metrics: crate::tables::TableMetrics,
    buckets: TableFragmentBuckets,
    projected: Option<docsight_core::TableBlock>,
    remaining_fragments: BTreeSet<usize>,
}

#[cfg(test)]
struct LayoutRunStats {
    stabilization_passes: usize,
    measure_passes: usize,
    header_hits: usize,
    header_misses: usize,
    header_entries: usize,
}

#[cfg(not(test))]
struct LayoutRunStats;

enum ActiveBlockState {
    Single(Box<Measured>),
    Table(Box<ActiveTableState>),
}

pub struct LayoutSession {
    doc: Document,
    geometries: Vec<SectionGeometry>,
    plan: PageBreakPlan,
    geometry_warnings: Vec<Diagnostic>,
    fonts: docsight_fonts::FontBook,
    header_cache: HeaderFooterCache,
    total_pages: u32,
    section_page_counts: Vec<u32>,
    active_blocks: HashMap<usize, ActiveBlockState>,
    #[cfg(test)]
    stabilization_passes: usize,
}

impl LayoutSession {
    pub fn new(doc: Document) -> Result<Self, DocsightError> {
        Self::new_with_budget(doc, &docsight_core::ResourceBudget::default())
    }

    pub fn new_with_budget(
        doc: Document,
        budget: &docsight_core::ResourceBudget,
    ) -> Result<Self, DocsightError> {
        budget.validate()?;
        let fonts = docsight_fonts::FontBook::normalized_with_budget(budget)?;
        Self::build(doc, fonts, budget.max_pages)
    }

    pub fn new_with_fonts(
        doc: Document,
        fonts: &docsight_fonts::FontBook,
    ) -> Result<Self, DocsightError> {
        Self::build(doc, fonts.clone(), None)
    }

    pub fn new_with_fonts_and_budget(
        doc: Document,
        fonts: &docsight_fonts::FontBook,
        budget: &docsight_core::ResourceBudget,
    ) -> Result<Self, DocsightError> {
        budget.validate()?;
        Self::build(doc, fonts.clone(), budget.max_pages)
    }

    fn build(
        doc: Document,
        fonts: docsight_fonts::FontBook,
        max_pages: Option<u32>,
    ) -> Result<Self, DocsightError> {
        let ranges = section_ranges(&doc)?;
        let mut geometry_warnings = Vec::new();
        let mut geometries = Vec::with_capacity(doc.sections.len());
        for section in &doc.sections {
            let (geometry, section_warnings) = SectionGeometry::from_section(section)?;
            geometries.push(geometry);
            geometry_warnings.extend(section_warnings);
        }
        let mut alt_used = BTreeSet::new();
        collect_alt_fonts_in_blocks(&doc.blocks, &doc.font_table, &fonts, &mut alt_used);
        for section in &doc.sections {
            for hf in &section.headers_footers {
                collect_alt_fonts_in_blocks(&hf.blocks, &doc.font_table, &fonts, &mut alt_used);
            }
        }
        for (primary, alt) in alt_used {
            geometry_warnings.push(Diagnostic {
                code: "DOCX_FONT_ALT_NAME_USED".to_owned(),
                severity: DiagnosticSeverity::Warning,
                message: format!(
                    "font family '{primary}' is unavailable; using declared altName '{alt}'"
                ),
                effect: "text metrics and rasterized glyphs use the alternate font family from fontTable.xml".to_owned(),
                object: None,
                page: None,
                occurrences: None,
            });
        }
        let (mut measured, contextual_spacing) =
            measure_block_summaries(&doc, &ranges, &geometries, &fonts)?;
        let keep_chains = build_keep_chains(&doc, &measured, &ranges);
        let mut header_cache = HeaderFooterCache::default();
        let mut hints = LayoutHints {
            total: 1,
            sections: vec![1; doc.sections.len()],
        };
        let mut stabilized: Option<PageBreakPlan> = None;
        let mut stabilization_passes = 0_usize;

        for _ in 0..MAX_LAYOUT_STABILIZATION_PASSES {
            stabilization_passes += 1;
            let plan = paginate(
                &doc,
                &ranges,
                &geometries,
                &measured,
                &keep_chains,
                &fonts,
                &hints,
                &mut header_cache,
                max_pages,
            )?;
            let actual = compute_layout_hints(&plan, doc.sections.len())?;
            if hints == actual {
                stabilized = Some(plan);
                break;
            }
            hints = actual;
        }
        drop(measured.drain(..));
        drop(keep_chains);

        let Some(mut plan) = stabilized else {
            return Err(DocsightError::ResourceLimit {
                resource: "DOCX pagination stabilization passes".to_owned(),
                limit: MAX_LAYOUT_STABILIZATION_PASSES as u64,
            });
        };
        plan.contextual_spacing = contextual_spacing;

        let total_pages =
            u32::try_from(plan.pages.len()).map_err(|_| DocsightError::ResourceLimit {
                resource: "layout page count".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        let mut section_page_counts = vec![0_u32; doc.sections.len()];
        for record in &plan.pages {
            for section in &record.sections {
                let count = section_page_counts.get_mut(*section).ok_or_else(|| {
                    DocsightError::BackendFailure {
                        backend: "docsight-layout".to_owned(),
                        message: "page record references an undeclared section".to_owned(),
                    }
                })?;
                *count = count
                    .checked_add(1)
                    .ok_or_else(|| DocsightError::ResourceLimit {
                        resource: "layout section page count".to_owned(),
                        limit: u64::from(u32::MAX),
                    })?;
            }
        }

        #[cfg(not(test))]
        let _ = stabilization_passes;
        Ok(Self {
            doc,
            geometries,
            plan,
            geometry_warnings,
            fonts,
            header_cache,
            total_pages,
            section_page_counts,
            active_blocks: HashMap::new(),
            #[cfg(test)]
            stabilization_passes,
        })
    }

    pub fn page_count(&self) -> u32 {
        self.total_pages
    }

    pub fn emit_page(&mut self, page_num: u32) -> Result<LaidOutPage, DocsightError> {
        let page_index = page_position(page_num)?;
        if page_index >= self.plan.pages.len() {
            return Err(page_outside_allocation(page_num));
        }
        let (page, _) = self.emit_page_internal(page_index, None, None)?;
        Ok(page)
    }

    pub fn finish(self) -> Result<LaidOutDocument, DocsightError> {
        let (laid_out, _) = self.finish_with_stats()?;
        Ok(laid_out)
    }

    fn finish_with_stats(mut self) -> Result<(LaidOutDocument, LayoutRunStats), DocsightError> {
        let page_count = self.plan.pages.len();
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
            format!(
                "DOCX visual text uses bundled DejaVu Sans, Liberation Serif and Liberation Mono under {}",
                docsight_fonts::NORMALIZED_PROFILE
            ),
            "source font names remain in the IR; line breaks, pagination and geometry describe the normalized view, not the authoring application's appearance",
        ));
        warnings.extend(std::mem::take(&mut self.geometry_warnings));
        warnings.extend(std::mem::take(&mut self.plan.warnings));

        let mut doc_pages: Vec<Page> = self
            .plan
            .pages
            .iter()
            .map(|record| Page {
                number: record.number,
                width_pt: record.geometry.page_width,
                height_pt: record.geometry.page_height,
                rotation: 0,
                user_unit: 1.0,
                section_index: Some(self.doc.sections[record.section].section_index),
                block_ids: Vec::new(),
                continued_block_ids: Vec::new(),
                overlays: Vec::new(),
            })
            .collect();

        if self.doc.blocks.len() != self.plan.placements.len() {
            return Err(DocsightError::BackendFailure {
                backend: "docsight-layout".to_owned(),
                message: "pagination did not place every DOCX block exactly once".to_owned(),
            });
        }
        let mut laid_pages = Vec::with_capacity(page_count);
        let mut used_fonts = RecordedFonts::default();
        let mut ordered_warnings: Vec<(usize, usize, Diagnostic)> = Vec::new();
        let mut has_page_bottom_footnotes = false;
        let mut placed_footnotes: BTreeSet<usize> = BTreeSet::new();
        let mut block_targets: Vec<Option<BlockEmitTarget>> =
            (0..self.doc.blocks.len()).map(|_| None).collect();
        for (index, placement) in self.plan.placements.iter().enumerate() {
            if placement.is_some() {
                block_targets[index] = Some(BlockEmitTarget {
                    page: None,
                    bbox: None,
                    continuations: Vec::new(),
                    projected_table: None,
                    projected_shape_blocks: None,
                    reading_order: u32::try_from(index + 1).map_err(|_| {
                        DocsightError::ResourceLimit {
                            resource: "DOCX layout blocks".to_owned(),
                            limit: u64::from(u32::MAX),
                        }
                    })?,
                });
            }
        }

        for (page_index, doc_page) in doc_pages.iter_mut().enumerate() {
            let mut target = PageEmitTarget {
                doc_page,
                block_targets: &mut block_targets,
                ordered_warnings: &mut ordered_warnings,
                placed_footnotes: &mut placed_footnotes,
                has_page_bottom_footnotes: &mut has_page_bottom_footnotes,
            };
            let (laid_page, page_used) =
                self.emit_page_internal(page_index, Some(&mut target), Some(&mut used_fonts))?;
            let _ = page_used;
            laid_pages.push(laid_page);
        }

        ordered_warnings.sort_by_key(|(block_idx, frag_idx, _)| (*block_idx, *frag_idx));
        warnings.extend(ordered_warnings.into_iter().map(|(_, _, diag)| diag));

        let mut updated_blocks = Vec::with_capacity(self.doc.blocks.len());
        let mut footnote_blocks = Vec::new();
        for (index, (mut block, target)) in self.doc.blocks.drain(..).zip(block_targets).enumerate()
        {
            if let Some(target) = target {
                block.page = target.page;
                block.bbox = target.bbox;
                block.reading_order = target.reading_order;
                block.continuations = target.continuations;
                if let Some(projected) = target.projected_table
                    && let docsight_core::BlockContent::Table(current) = &mut block.content
                {
                    *current = projected;
                }
                if let Some(projected_children) = target.projected_shape_blocks
                    && let docsight_core::BlockContent::Shape(shape) = &mut block.content
                {
                    shape.blocks = projected_children;
                }
                updated_blocks.push(block);
            } else if placed_footnotes.contains(&index) {
                footnote_blocks.push((index, block));
            }
        }
        if has_page_bottom_footnotes {
            let mut fn_by_index: HashMap<usize, Block> = footnote_blocks.into_iter().collect();
            for record in &self.plan.pages {
                if record.footnote_indices.is_empty() {
                    continue;
                }
                let page_bottom = record.geometry.content_bottom();
                let area_top =
                    (page_bottom - record.footnote_area_height).max(record.geometry.margin_top);
                let mut y = area_top + crate::paginate::FOOTNOTE_SEPARATOR_GAP;
                for &fn_idx in &record.footnote_indices {
                    let Some(mut fn_block) = fn_by_index.remove(&fn_idx) else {
                        continue;
                    };
                    let fn_geom = single_column_geometry(
                        &record.geometry,
                        record.geometry.full_content_width(),
                    );
                    let fn_metrics = measure_block(
                        &fn_block,
                        &fn_geom,
                        &self.doc.styles,
                        &self.doc.resources,
                        &self.fonts,
                        &self.doc.font_table,
                    )?;
                    let h = match fn_metrics {
                        Measured::Text(text) => {
                            let avail = (page_bottom - y).max(0.0);
                            let fit = text.lines_fitting(0, avail);
                            if fit > 0 {
                                text.fragment_height(&(0..fit))
                            } else {
                                0.0
                            }
                        }
                        Measured::Table(table) => table.height.min((page_bottom - y).max(0.0)),
                        Measured::Atomic { height } => height.min((page_bottom - y).max(0.0)),
                    };
                    fn_block.page = Some(record.number);
                    fn_block.bbox = Some(Rect::new(
                        record.geometry.margin_left,
                        y.min(page_bottom),
                        record.geometry.margin_left + record.geometry.full_content_width(),
                        (y + h.max(1.0))
                            .min(page_bottom)
                            .max(y.min(page_bottom) + 0.01),
                    )?);
                    fn_block.continuations.clear();
                    updated_blocks.push(fn_block);
                    y += h;
                }
            }
            updated_blocks
                .sort_by_key(|block| (block.page.unwrap_or(u32::MAX), block.reading_order));
            for (index, block) in updated_blocks.iter_mut().enumerate() {
                block.reading_order =
                    u32::try_from(index + 1).map_err(|_| DocsightError::ResourceLimit {
                        resource: "DOCX layout blocks".to_owned(),
                        limit: u64::from(u32::MAX),
                    })?;
            }
            for page in &mut doc_pages {
                page.block_ids.clear();
                page.continued_block_ids.clear();
            }
            for block in &updated_blocks {
                if let Some(page_num) = block.page
                    && let Some(page) = doc_pages.get_mut(page_position(page_num)?)
                {
                    page.block_ids.push(block.id);
                }
                for continuation in &block.continuations {
                    if let Some(page) = doc_pages.get_mut(page_position(continuation.page)?) {
                        page.continued_block_ids.push(block.id);
                    }
                }
            }
        }

        let block_page_map: HashMap<ObjectId, u32> = updated_blocks
            .iter()
            .filter_map(|block| block.page.map(|page| (block.id, page)))
            .collect();
        for bookmark in &mut self.doc.bookmarks {
            if let Some(block_id) = bookmark.block_id
                && let Some(&page) = block_page_map.get(&block_id)
            {
                bookmark.page = Some(page);
            }
        }

        anchor_links_and_comments(
            &self.doc.sha256,
            &updated_blocks,
            &mut self.doc.links,
            &mut self.doc.comments,
            &mut doc_pages,
            &mut warnings,
        )?;

        self.doc.pages = doc_pages;
        self.doc.blocks = updated_blocks;
        self.doc.warnings.append(&mut warnings);

        self.doc.resources.extend(used_fonts.resources);

        validate_canonical(&self.doc)?;
        let header_hits = self.header_cache.hits;
        let header_misses = self.header_cache.misses;
        #[cfg(test)]
        let header_entries = self.header_cache.entry_count();
        #[cfg(not(test))]
        let header_entries = 0_usize;
        #[cfg(test)]
        let stats = LayoutRunStats {
            stabilization_passes: self.stabilization_passes,
            measure_passes: 1,
            header_hits,
            header_misses,
            header_entries,
        };
        #[cfg(not(test))]
        let stats = {
            let _ = (header_hits, header_misses, header_entries);
            LayoutRunStats
        };
        Ok((
            LaidOutDocument {
                document: std::sync::Arc::new(self.doc),
                pages: laid_pages,
                fonts: self.fonts,
            },
            stats,
        ))
    }

    fn emit_page_internal(
        &mut self,
        page_index: usize,
        mut target: Option<&mut PageEmitTarget<'_>>,
        mut used_fonts: Option<&mut RecordedFonts>,
    ) -> Result<(LaidOutPage, usize), DocsightError> {
        let record = self.plan.pages[page_index].clone();
        let mut laid_page = LaidOutPage {
            number: record.number,
            width_pt: record.geometry.page_width,
            height_pt: record.geometry.page_height,
            runs: Vec::new(),
            borders: Vec::new(),
            images: Vec::new(),
            fills: Vec::new(),
            shapes: Vec::new(),
        };
        let frag_refs = self.plan.page_fragments[page_index].clone();
        let mut pending_table_commits: Vec<(usize, usize)> = Vec::new();
        let clear_consumed_buckets = target.is_some();
        for frag_ref in frag_refs {
            let block_index = frag_ref.block_index;
            let fragment_index = frag_ref.fragment_index;
            let Some(placement) = self.plan.placements[block_index].as_ref() else {
                continue;
            };
            let fragment = placement.fragments[fragment_index].clone();
            let fragment_count = placement.fragments.len();
            let section_idx = placement.section;
            let first_column = placement.fragments[0].column;
            let geometry = &self.geometries[section_idx];
            let block = &self.doc.blocks[block_index];
            let need_cache = fragment_count > 1;
            let mut single_owned;
            let active_ref = if need_cache {
                if !self.active_blocks.contains_key(&block_index) {
                    let measured = measure_block_for_emit(
                        block,
                        geometry,
                        first_column,
                        self.plan
                            .contextual_spacing
                            .get(block_index)
                            .copied()
                            .unwrap_or_default(),
                        &self.doc.styles,
                        &self.doc.resources,
                        &self.fonts,
                        &self.doc.font_table,
                    )?;
                    let state = if let Measured::Table(table) = measured {
                        let slices = placement
                            .fragments
                            .iter()
                            .map(|frag| {
                                frag.table_slice
                                    .ok_or_else(|| DocsightError::BackendFailure {
                                        backend: "docsight-layout".to_owned(),
                                        message: "table fragment has no measured slice".to_owned(),
                                    })
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        let buckets = bucket_table_fragments(&table, block.id, &slices, false)?;
                        let projected = if target.is_some() {
                            let mut cloned = table.table.clone();
                            crate::tables::clear_placements(&mut cloned);
                            Some(cloned)
                        } else {
                            None
                        };
                        ActiveBlockState::Table(Box::new(ActiveTableState {
                            metrics: *table,
                            buckets,
                            projected,
                            remaining_fragments: (0..fragment_count).collect(),
                        }))
                    } else {
                        ActiveBlockState::Single(Box::new(measured))
                    };
                    self.active_blocks.insert(block_index, state);
                }
                self.active_blocks.get_mut(&block_index)
            } else {
                let measured = measure_block_for_emit(
                    block,
                    geometry,
                    first_column,
                    self.plan
                        .contextual_spacing
                        .get(block_index)
                        .copied()
                        .unwrap_or_default(),
                    &self.doc.styles,
                    &self.doc.resources,
                    &self.fonts,
                    &self.doc.font_table,
                )?;
                let state = if let Measured::Table(table) = measured {
                    let slices = placement
                        .fragments
                        .iter()
                        .map(|frag| {
                            frag.table_slice
                                .ok_or_else(|| DocsightError::BackendFailure {
                                    backend: "docsight-layout".to_owned(),
                                    message: "table fragment has no measured slice".to_owned(),
                                })
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    let buckets = bucket_table_fragments(&table, block.id, &slices, false)?;
                    let projected = if target.is_some() {
                        let mut cloned = table.table.clone();
                        crate::tables::clear_placements(&mut cloned);
                        Some(cloned)
                    } else {
                        None
                    };
                    ActiveBlockState::Table(Box::new(ActiveTableState {
                        metrics: *table,
                        buckets,
                        projected,
                        remaining_fragments: (0..fragment_count).collect(),
                    }))
                } else {
                    ActiveBlockState::Single(Box::new(measured))
                };
                single_owned = Some(state);
                single_owned.as_mut()
            };
            let x_offset = geometry.column_offset_x(fragment.column);
            let col_width = geometry.column_width(fragment.column);
            let mut fills = Vec::new();
            let mut shapes = Vec::new();
            let mut projected_shape_children: Option<Vec<Block>> = None;
            let mut text_start_char_opt = None;
            let (height, mut runs, mut borders, mut images) = match active_ref {
                Some(ActiveBlockState::Single(measured)) => match measured.as_ref() {
                    Measured::Text(text) => {
                        if fragment_index > 0 {
                            text_start_char_opt =
                                text.lines.get(fragment.lines.start).map(|l| l.start_char);
                        }
                        (
                            text.fragment_height(&fragment.lines),
                            text.emit(
                                &fragment.lines,
                                fragment.top,
                                &self.fonts,
                                &self.doc.font_table,
                            )?,
                            Vec::new(),
                            Vec::new(),
                        )
                    }
                    Measured::Atomic { .. } => {
                        let emitted = emit_atomic(
                            block,
                            geometry,
                            fragment.top,
                            &self.doc.styles,
                            &self.doc.resources,
                            &self.fonts,
                            &self.doc.font_table,
                        )?;
                        if let Some(t) = target.as_deref_mut() {
                            match &block.content {
                                docsight_core::BlockContent::Figure(figure)
                                    if figure.floating.is_some() =>
                                {
                                    if let Some(anchor) = &figure.floating {
                                        t.ordered_warnings.push((
                                            block_index,
                                            fragment_index,
                                            Diagnostic {
                                                code: "DOCX_FLOATING_WRAP_APPROXIMATED".to_owned(),
                                                severity: DiagnosticSeverity::Warning,
                                                message: format!(
                                                    "floating figure {} with {:?} wrap is positioned at its anchor offset without text reflow",
                                                    block.id, anchor.wrap
                                                ),
                                                effect: "the image is drawn at its anchor offset; surrounding body text does not wrap around it".to_owned(),
                                                object: Some(block.id),
                                                page: Some(fragment.page),
                                                occurrences: None,
                                            },
                                        ));
                                    }
                                }
                                docsight_core::BlockContent::Shape(shape)
                                    if shape.floating.is_some() =>
                                {
                                    if let Some(anchor) = &shape.floating {
                                        t.ordered_warnings.push((
                                            block_index,
                                            fragment_index,
                                            Diagnostic {
                                                code: "DOCX_FLOATING_WRAP_APPROXIMATED".to_owned(),
                                                severity: DiagnosticSeverity::Warning,
                                                message: format!(
                                                    "floating shape {} with {:?} wrap is positioned at its anchor offset without text reflow",
                                                    block.id, anchor.wrap
                                                ),
                                                effect: "the shape is drawn at its anchor offset; surrounding body text does not wrap around it".to_owned(),
                                                object: Some(block.id),
                                                page: Some(fragment.page),
                                                occurrences: None,
                                            },
                                        ));
                                    }
                                }
                                _ => {}
                            }
                            for mut warning in emitted.warnings {
                                if warning.page.is_none() {
                                    warning.page = Some(fragment.page);
                                }
                                t.ordered_warnings
                                    .push((block_index, fragment_index, warning));
                            }
                        }
                        fills.extend(emitted.fills);
                        shapes.extend(emitted.shapes);
                        projected_shape_children = emitted.projected_shape_blocks;
                        (
                            emitted.height,
                            emitted.runs,
                            emitted.borders,
                            emitted.images,
                        )
                    }
                    Measured::Table(_) => {
                        return Err(DocsightError::BackendFailure {
                            backend: "docsight-layout".to_owned(),
                            message: "layout emission state mismatch".to_owned(),
                        });
                    }
                },
                Some(ActiveBlockState::Table(state)) => {
                    if fragment_index == 0
                        && let Some(t) = target.as_deref_mut()
                    {
                        for warning in &state.metrics.warnings {
                            t.ordered_warnings.push((block_index, 0, warning.clone()));
                        }
                    }
                    if let Some(t) = target.as_deref_mut() {
                        for mut warning in state.buckets.warnings[fragment_index].clone() {
                            if warning.page.is_none() {
                                warning.page = Some(fragment.page);
                            }
                            t.ordered_warnings
                                .push((block_index, fragment_index, warning));
                        }
                    }
                    let (start, end) =
                        fragment
                            .table_slice
                            .ok_or_else(|| DocsightError::BackendFailure {
                                backend: "docsight-layout".to_owned(),
                                message: "table fragment has no measured slice".to_owned(),
                            })?;
                    let repeat_h =
                        if fragment.table_is_continuation && state.metrics.header_height > 0.0 {
                            state.metrics.header_height
                        } else {
                            0.0
                        };
                    let delta = fragment.top + repeat_h - start;
                    if let Some(current) = state.projected.as_mut() {
                        crate::tables::project_cells(
                            current,
                            &state.metrics.table,
                            &state.metrics,
                            &crate::tables::TableFragment {
                                page: fragment.page,
                                start,
                                end,
                                dx: x_offset,
                                dy: delta,
                            },
                        )?;
                    }
                    if fragment_index > 0 {
                        text_start_char_opt = Some(state.metrics.text_start(start));
                    }
                    let (mut runs, mut borders, mut images) = (Vec::new(), Vec::new(), Vec::new());
                    if repeat_h > 0.0 {
                        let mut hdr = bucket_table_fragments(
                            &state.metrics,
                            block.id,
                            &[(0.0, repeat_h)],
                            true,
                        )?;
                        for mut run in std::mem::take(&mut hdr.runs[0]) {
                            crate::tables::translate_run(&mut run, 0.0, fragment.top);
                            runs.push(run);
                        }
                        for mut border in std::mem::take(&mut hdr.borders[0]) {
                            border.rect = crate::tables::translate(border.rect, 0.0, fragment.top)?;
                            borders.push(border);
                        }
                        for mut fill in std::mem::take(&mut hdr.fills[0]) {
                            fill.rect = crate::tables::translate(fill.rect, 0.0, fragment.top)?;
                            fills.push(fill);
                        }
                        for mut image in std::mem::take(&mut hdr.images[0]) {
                            image.rect = crate::tables::translate(image.rect, 0.0, fragment.top)?;
                            images.push(image);
                        }
                        for mut shape in std::mem::take(&mut hdr.shapes[0]) {
                            translate_shape(&mut shape, 0.0, fragment.top)?;
                            shapes.push(shape);
                        }
                        if let Some(t) = target.as_deref_mut() {
                            for mut warning in std::mem::take(&mut hdr.warnings[0]) {
                                if warning.page.is_none() {
                                    warning.page = Some(fragment.page);
                                }
                                t.ordered_warnings
                                    .push((block_index, fragment_index, warning));
                            }
                        }
                    }
                    if need_cache {
                        for run in &state.buckets.runs[fragment_index] {
                            let mut cloned = run.clone();
                            crate::tables::translate_run(&mut cloned, 0.0, delta);
                            runs.push(cloned);
                        }
                        for border in &state.buckets.borders[fragment_index] {
                            let mut cloned = border.clone();
                            cloned.rect = crate::tables::translate(cloned.rect, 0.0, delta)?;
                            borders.push(cloned);
                        }
                        for fill in &state.buckets.fills[fragment_index] {
                            let mut cloned = fill.clone();
                            cloned.rect = crate::tables::translate(cloned.rect, 0.0, delta)?;
                            fills.push(cloned);
                        }
                        for image in &state.buckets.images[fragment_index] {
                            let mut cloned = image.clone();
                            cloned.rect = crate::tables::translate(cloned.rect, 0.0, delta)?;
                            images.push(cloned);
                        }
                        for shape in &state.buckets.shapes[fragment_index] {
                            let mut cloned = shape.clone();
                            translate_shape(&mut cloned, 0.0, delta)?;
                            shapes.push(cloned);
                        }
                        pending_table_commits.push((block_index, fragment_index));
                    } else {
                        for mut run in std::mem::take(&mut state.buckets.runs[fragment_index]) {
                            crate::tables::translate_run(&mut run, 0.0, delta);
                            runs.push(run);
                        }
                        for mut border in std::mem::take(&mut state.buckets.borders[fragment_index])
                        {
                            border.rect = crate::tables::translate(border.rect, 0.0, delta)?;
                            borders.push(border);
                        }
                        for mut fill in std::mem::take(&mut state.buckets.fills[fragment_index]) {
                            fill.rect = crate::tables::translate(fill.rect, 0.0, delta)?;
                            fills.push(fill);
                        }
                        for mut image in std::mem::take(&mut state.buckets.images[fragment_index]) {
                            image.rect = crate::tables::translate(image.rect, 0.0, delta)?;
                            images.push(image);
                        }
                        for mut shape in std::mem::take(&mut state.buckets.shapes[fragment_index]) {
                            translate_shape(&mut shape, 0.0, delta)?;
                            shapes.push(shape);
                        }
                        if let (Some(t), Some(projected)) =
                            (target.as_deref_mut(), state.projected.take())
                            && let Some(bt) = t.block_targets[block_index].as_mut()
                        {
                            bt.projected_table = Some(projected);
                        }
                    }
                    if fragment_index == 0 && !state.metrics.fixed_floating_images.is_empty() {
                        laid_page
                            .images
                            .extend(state.metrics.fixed_floating_images.iter().cloned());
                    }
                    if fragment_index == 0 && !state.metrics.fixed_floating_shapes.is_empty() {
                        laid_page
                            .shapes
                            .extend(state.metrics.fixed_floating_shapes.iter().cloned());
                    }
                    if fragment_index == 0 && !state.metrics.fixed_floating_runs.is_empty() {
                        laid_page
                            .runs
                            .extend(state.metrics.fixed_floating_runs.iter().cloned());
                    }
                    (repeat_h + (end - start), runs, borders, images)
                }
                _ => {
                    return Err(DocsightError::BackendFailure {
                        backend: "docsight-layout".to_owned(),
                        message: "layout emission state mismatch".to_owned(),
                    });
                }
            };
            let floating_fixed_x = match &block.content {
                docsight_core::BlockContent::Figure(figure) => figure
                    .floating
                    .as_ref()
                    .and_then(|anchor| anchor.horizontal_from.as_deref())
                    .is_some_and(|from| from == "page" || from == "margin"),
                docsight_core::BlockContent::Shape(shape) => shape
                    .floating
                    .as_ref()
                    .and_then(|anchor| anchor.horizontal_from.as_deref())
                    .is_some_and(|from| from == "page" || from == "margin"),
                _ => false,
            };
            let effective_x_offset = if floating_fixed_x { 0.0 } else { x_offset };
            let bbox = if matches!(block.content, docsight_core::BlockContent::Figure(_)) {
                let image = images
                    .first()
                    .ok_or_else(|| DocsightError::BackendFailure {
                        backend: "docsight-layout".to_owned(),
                        message: format!("figure {} has no image placement", block.id),
                    })?;
                crate::tables::translate(image.rect, effective_x_offset, 0.0)?
            } else if matches!(block.content, docsight_core::BlockContent::Shape(_))
                && let Some(shape) = shapes.first()
            {
                crate::tables::translate(shape.rect, effective_x_offset, 0.0)?
            } else {
                Rect::new(
                    geometry.margin_left + x_offset,
                    fragment.top,
                    geometry.margin_left + x_offset + col_width,
                    fragment.top + height,
                )?
            };
            if let Some(p_borders) = &block.format.borders {
                for (side, border) in p_borders.iter().enumerate() {
                    if let Some(border) = border
                        && border.width_pt > 0.0
                    {
                        let w = border.width_pt;
                        let b_rect = match side {
                            0 => Rect::new(bbox.x0, bbox.y0, bbox.x1, bbox.y0 + w)?,
                            1 => Rect::new(bbox.x1 - w, bbox.y0, bbox.x1, bbox.y1)?,
                            2 => Rect::new(bbox.x0, bbox.y1 - w, bbox.x1, bbox.y1)?,
                            _ => Rect::new(bbox.x0, bbox.y0, bbox.x0 + w, bbox.y1)?,
                        };
                        borders.push(BorderLayout {
                            rect: b_rect,
                            color_argb: border.color_argb,
                        });
                    }
                }
            }
            if let Some(t) = target.as_deref_mut()
                && let Some(bt) = t.block_targets[block_index].as_mut()
            {
                if fragment_index == 0 {
                    bt.page = Some(fragment.page);
                    bt.bbox = Some(bbox);
                    t.doc_page.block_ids.push(block.id);
                } else if bt.page == Some(fragment.page) {
                    if let Some(primary) = bt.bbox {
                        bt.bbox = Some(Rect::new(
                            primary.x0.min(bbox.x0),
                            primary.y0.min(bbox.y0),
                            primary.x1.max(bbox.x1),
                            primary.y1.max(bbox.y1),
                        )?);
                    }
                } else if bt
                    .continuations
                    .last()
                    .is_some_and(|previous| previous.page == fragment.page)
                {
                    if let Some(previous) = bt.continuations.last_mut() {
                        previous.bbox = Rect::new(
                            previous.bbox.x0.min(bbox.x0),
                            previous.bbox.y0.min(bbox.y0),
                            previous.bbox.x1.max(bbox.x1),
                            previous.bbox.y1.max(bbox.y1),
                        )?;
                    }
                } else {
                    let text_start_char =
                        text_start_char_opt.ok_or_else(|| DocsightError::BackendFailure {
                            backend: "docsight-layout".to_owned(),
                            message: format!(
                                "continuation of block {} has no first line",
                                block.id
                            ),
                        })?;
                    bt.continuations.push(BlockContinuation {
                        page: fragment.page,
                        bbox,
                        text_start_char,
                    });
                    t.doc_page.continued_block_ids.push(block.id);
                }
            }
            if let Some(mut children) = projected_shape_children {
                for child in &mut children {
                    child.page = Some(fragment.page);
                    if let Some(child_bbox) = child.bbox {
                        child.bbox = Some(crate::tables::translate(
                            child_bbox,
                            effective_x_offset,
                            0.0,
                        )?);
                    }
                }
                if let Some(t) = target.as_deref_mut()
                    && let Some(bt) = t.block_targets[block_index].as_mut()
                {
                    bt.projected_shape_blocks = Some(children);
                }
            }
            let run_x_offset = if matches!(block.content, docsight_core::BlockContent::Shape(_)) {
                effective_x_offset
            } else {
                x_offset
            };
            for run in &mut runs {
                crate::tables::translate_run(run, run_x_offset, 0.0);
            }
            for border in &mut borders {
                border.rect = crate::tables::translate(border.rect, x_offset, 0.0)?;
            }
            for image in &mut images {
                image.rect = crate::tables::translate(image.rect, effective_x_offset, 0.0)?;
            }
            for fill in &mut fills {
                fill.rect = crate::tables::translate(fill.rect, x_offset, 0.0)?;
            }
            for shape in &mut shapes {
                translate_shape(shape, effective_x_offset, 0.0)?;
            }
            laid_page.runs.extend(runs);
            laid_page.borders.extend(borders);
            laid_page.images.extend(images);
            laid_page.fills.extend(fills);
            laid_page.shapes.extend(shapes);
        }

        if !record.footnote_indices.is_empty() {
            if let Some(t) = target.as_deref_mut() {
                *t.has_page_bottom_footnotes = true;
            }
            let page_bottom = record.geometry.content_bottom();
            let area_top =
                (page_bottom - record.footnote_area_height).max(record.geometry.margin_top);
            let sep_y = (area_top + 4.0).max(record.geometry.margin_top);
            let sep_width = (record.geometry.full_content_width() / 3.0).max(1.0);
            laid_page.fills.push(FillLayout {
                rect: Rect::new(
                    record.geometry.margin_left,
                    sep_y,
                    record.geometry.margin_left + sep_width,
                    sep_y + 0.5,
                )?,
                color_argb: 0xFF60_6060,
            });
            let mut y = area_top + crate::paginate::FOOTNOTE_SEPARATOR_GAP;
            let fn_geom =
                single_column_geometry(&record.geometry, record.geometry.full_content_width());
            for &fn_idx in &record.footnote_indices {
                let fn_block = &self.doc.blocks[fn_idx];
                let fn_metrics = measure_block(
                    fn_block,
                    &fn_geom,
                    &self.doc.styles,
                    &self.doc.resources,
                    &self.fonts,
                    &self.doc.font_table,
                )?;
                let h = match fn_metrics {
                    Measured::Text(text_metrics) => {
                        let avail = (page_bottom - y).max(0.0);
                        let fit = text_metrics.lines_fitting(0, avail);
                        let h = if fit > 0 {
                            text_metrics.fragment_height(&(0..fit))
                        } else {
                            0.0
                        };
                        if fit > 0 {
                            let runs = text_metrics.emit(
                                &(0..fit),
                                y,
                                &self.fonts,
                                &self.doc.font_table,
                            )?;
                            laid_page.runs.extend(runs);
                        }
                        h
                    }
                    Measured::Table(table) => table.height.min((page_bottom - y).max(0.0)),
                    Measured::Atomic { height } => height.min((page_bottom - y).max(0.0)),
                };
                if let Some(t) = target.as_deref_mut() {
                    t.placed_footnotes.insert(fn_idx);
                    t.doc_page.block_ids.push(fn_block.id);
                }
                y += h;
            }
        }

        let section_pages = self.section_page_counts[record.section];
        let mut header_warnings = Vec::new();
        project_headers_footers_for_page(
            &self.doc.sha256,
            &self.doc.sections,
            &record,
            self.total_pages,
            section_pages,
            &self.doc.styles,
            &self.doc.resources,
            &self.fonts,
            &self.doc.font_table,
            target.as_deref_mut().map(|t| &mut *t.doc_page),
            &mut laid_page,
            &mut self.header_cache,
            &mut header_warnings,
        )?;
        if let Some(t) = target.as_deref_mut() {
            for warning in header_warnings {
                t.ordered_warnings.push((usize::MAX, page_index, warning));
            }
        }

        let mut local_fonts = 0_usize;
        for run in &mut laid_page.runs {
            let face = self.fonts.resolve(&run.font_family, run.bold, run.italic)?;
            run.text = face.decoded_text(&run.text)?;
            run.font_family = face.family.clone();
            if let Some(used) = used_fonts.as_deref_mut()
                && used.seen.insert(face.sha256.clone())
            {
                let target = format!("opentype:{}", face.sha256);
                used.resources.push(docsight_core::Resource {
                    id: ObjectId::new("font", &self.doc.sha256, &target)?,
                    kind: docsight_core::ResourceKind::Font,
                    name: format!("{};bold={};italic={}", face.family, face.bold, face.italic),
                    target,
                    mime_type: Some("font/ttf".to_owned()),
                    content_sha256: Some(face.sha256),
                });
                local_fonts += 1;
            }
        }
        for (block_index, fragment_index) in pending_table_commits {
            if let Some(ActiveBlockState::Table(state)) = self.active_blocks.get_mut(&block_index) {
                state.remaining_fragments.remove(&fragment_index);
                if clear_consumed_buckets {
                    state.buckets.runs[fragment_index] = Vec::new();
                    state.buckets.borders[fragment_index] = Vec::new();
                    state.buckets.fills[fragment_index] = Vec::new();
                    state.buckets.images[fragment_index] = Vec::new();
                    state.buckets.shapes[fragment_index] = Vec::new();
                }
                if state.remaining_fragments.is_empty() {
                    if let (Some(t), Some(projected)) =
                        (target.as_deref_mut(), state.projected.take())
                        && let Some(bt) = t.block_targets[block_index].as_mut()
                    {
                        bt.projected_table = Some(projected);
                    }
                    self.active_blocks.remove(&block_index);
                }
            }
        }
        Ok((laid_page, local_fonts))
    }
}

struct BlockEmitTarget {
    page: Option<u32>,
    bbox: Option<Rect>,
    continuations: Vec<BlockContinuation>,
    projected_table: Option<docsight_core::TableBlock>,
    projected_shape_blocks: Option<Vec<Block>>,
    reading_order: u32,
}

struct PageEmitTarget<'a> {
    doc_page: &'a mut Page,
    block_targets: &'a mut [Option<BlockEmitTarget>],
    ordered_warnings: &'a mut Vec<(usize, usize, Diagnostic)>,
    placed_footnotes: &'a mut BTreeSet<usize>,
    has_page_bottom_footnotes: &'a mut bool,
}

#[derive(Default)]
struct RecordedFonts {
    seen: BTreeSet<String>,
    resources: Vec<docsight_core::Resource>,
}

fn single_column_geometry(geometry: &SectionGeometry, width: f32) -> SectionGeometry {
    let extra_w = geometry.full_content_width() - width;
    SectionGeometry {
        columns: 1,
        column_widths: None,
        column_spacings: None,
        margin_right: (geometry.margin_right + extra_w).max(0.0),
        ..geometry.clone()
    }
}

#[allow(clippy::too_many_arguments)]
fn measure_block_for_emit(
    block: &Block,
    geometry: &SectionGeometry,
    first_column: u32,
    contextual: ContextualSpacing,
    styles: &[docsight_core::Style],
    resources: &[docsight_core::Resource],
    fonts: &docsight_fonts::FontBook,
    font_table: &[docsight_core::FontDeclaration],
) -> Result<Measured, DocsightError> {
    let col0_w = geometry.column_width(0);
    let col_w = geometry.column_width(first_column);
    let remeasured = first_column > 0 && (col_w - col0_w).abs() > 0.001;
    let active_geom = if remeasured {
        single_column_geometry(geometry, col_w)
    } else {
        geometry.clone()
    };
    let mut measured = measure_block(block, &active_geom, styles, resources, fonts, font_table)?;
    if !remeasured && let Measured::Text(ref mut text) = measured {
        if contextual.zero_before {
            text.space_before = 0.0;
        }
        if contextual.zero_after {
            text.space_after = 0.0;
        }
    }
    Ok(measured)
}

pub fn layout_docx(doc: Document) -> Result<LaidOutDocument, DocsightError> {
    layout_docx_with_budget(doc, &docsight_core::ResourceBudget::default())
}

pub fn layout_docx_with_budget(
    doc: Document,
    budget: &docsight_core::ResourceBudget,
) -> Result<LaidOutDocument, DocsightError> {
    budget.validate()?;
    let fonts = docsight_fonts::FontBook::normalized_with_budget(budget)?;
    let (laid_out, _) = layout_docx_core_with_fonts(doc, &fonts, budget.max_pages)?;
    Ok(laid_out)
}

pub fn layout_docx_with_fonts(
    doc: Document,
    fonts: &docsight_fonts::FontBook,
) -> Result<LaidOutDocument, DocsightError> {
    let (laid_out, _) = layout_docx_core_with_fonts(doc, fonts, None)?;
    Ok(laid_out)
}

pub fn layout_docx_with_fonts_and_budget(
    doc: Document,
    fonts: &docsight_fonts::FontBook,
    budget: &docsight_core::ResourceBudget,
) -> Result<LaidOutDocument, DocsightError> {
    budget.validate()?;
    let (laid_out, _) = layout_docx_core_with_fonts(doc, fonts, budget.max_pages)?;
    Ok(laid_out)
}

#[cfg(test)]
fn layout_docx_core(doc: Document) -> Result<(LaidOutDocument, LayoutRunStats), DocsightError> {
    let fonts = docsight_fonts::FontBook::normalized()?;
    layout_docx_core_with_fonts(doc, &fonts, None)
}

fn layout_docx_core_with_fonts(
    doc: Document,
    fonts: &docsight_fonts::FontBook,
    max_pages: Option<u32>,
) -> Result<(LaidOutDocument, LayoutRunStats), DocsightError> {
    LayoutSession::build(doc, fonts.clone(), max_pages)?.finish_with_stats()
}

fn collect_alt_fonts_in_blocks(
    blocks: &[Block],
    font_table: &[docsight_core::FontDeclaration],
    fonts: &docsight_fonts::FontBook,
    alt_used: &mut std::collections::BTreeSet<(String, String)>,
) {
    for block in blocks {
        for run in &block.inline_runs {
            for candidate in [
                run.format.font_family.as_deref(),
                run.format.font_family_ea.as_deref(),
                run.format.font_family_cs.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                let bold = run.format.bold.unwrap_or(false);
                let italic = run.format.italic.unwrap_or(false);
                if let (_, Some((primary, alt))) =
                    crate::bidi::resolve_font_with_alt(candidate, font_table, bold, italic, fonts)
                {
                    alt_used.insert((primary.to_owned(), alt.to_owned()));
                }
            }
        }
        match &block.content {
            docsight_core::BlockContent::Table(table) => {
                for cell in &table.cells {
                    collect_alt_fonts_in_blocks(&cell.blocks, font_table, fonts, alt_used);
                }
            }
            docsight_core::BlockContent::Shape(shape) => {
                collect_alt_fonts_in_blocks(&shape.blocks, font_table, fonts, alt_used);
            }
            _ => {}
        }
    }
}

pub(crate) fn measure_block_summaries(
    doc: &Document,
    ranges: &[SectionRange],
    geometries: &[SectionGeometry],
    fonts: &docsight_fonts::FontBook,
) -> Result<(Vec<BlockSummary>, Vec<ContextualSpacing>), DocsightError> {
    let mut measured = Vec::with_capacity(doc.blocks.len());
    let mut wrap_scratch = crate::font::WrapScratch::default();
    for range in ranges {
        for block in &doc.blocks[range.blocks.clone()] {
            measured.push(
                measure_block_summary(
                    block,
                    &geometries[range.section],
                    &doc.styles,
                    &doc.resources,
                    fonts,
                    &doc.font_table,
                    &mut wrap_scratch,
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
    let mut contextual = vec![ContextualSpacing::default(); doc.blocks.len()];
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
                if let BlockSummary::Text(metrics) = &mut before[index - 1]
                    && previous.format.contextual_spacing == Some(true)
                {
                    metrics.space_after = 0.0;
                    contextual[index - 1].zero_after = true;
                }
                if let BlockSummary::Text(metrics) = &mut after[0]
                    && current.format.contextual_spacing == Some(true)
                {
                    metrics.space_before = 0.0;
                    contextual[index].zero_before = true;
                }
            }
        }
    }
    Ok((measured, contextual))
}

pub(crate) fn compute_layout_hints(
    pagination: &PageBreakPlan,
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
    shapes: Vec<Vec<ShapeLayout>>,
    warnings: Vec<Vec<Diagnostic>>,
}

pub(crate) fn translate_shape(
    shape: &mut ShapeLayout,
    x: f32,
    y: f32,
) -> Result<(), DocsightError> {
    shape.rect = crate::tables::translate(shape.rect, x, y)?;
    if let Some((x0, y0, x1, y1)) = shape.line_points.as_mut() {
        *x0 += x;
        *y0 += y;
        *x1 += x;
        *y1 += y;
    }
    Ok(())
}

fn bucket_table_fragments(
    table: &crate::tables::TableMetrics,
    table_id: ObjectId,
    slices: &[(f32, f32)],
    clip_runs: bool,
) -> Result<TableFragmentBuckets, DocsightError> {
    let count = slices.len();
    let mut runs_by_frag = vec![Vec::new(); count];
    let mut borders_by_frag = vec![Vec::new(); count];
    let mut fills_by_frag = vec![Vec::new(); count];
    let mut images_by_frag = vec![Vec::new(); count];
    let mut shapes_by_frag = vec![Vec::new(); count];
    let mut warnings_by_frag = vec![Vec::new(); count];

    for run in &table.emitted.runs {
        if clip_runs {
            for (idx, &(start, end)) in slices.iter().enumerate() {
                if run.bbox.y0 < end - 0.001 && run.bbox.y1 > start + 0.001 {
                    let mut clipped = run.clone();
                    clipped.bbox.y0 = clipped.bbox.y0.max(start);
                    clipped.bbox.y1 = clipped.bbox.y1.min(end).max(clipped.bbox.y0 + 0.01);
                    runs_by_frag[idx].push(clipped);
                }
            }
            continue;
        }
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
    for shape in &table.emitted.shapes {
        let mut idx = slices.partition_point(|&(_, end)| end + 0.001 < shape.rect.y0);
        while let Some(&(start, end)) = slices.get(idx) {
            if start - 0.001 > shape.rect.y1 {
                break;
            }
            let (clipped_opt, was_clipped) = clip_shape_vertical(shape, start, end)?;
            if was_clipped {
                warnings_by_frag[idx].push(Diagnostic {
                    code: "DOCX_SHAPE_VISUAL_OMITTED".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "shape inside table {table_id} spans a page or slice boundary and cannot be split faithfully"
                    ),
                    effect: "non-rectangular or cross-slice shape geometry is clipped or omitted across the split boundary".to_owned(),
                    object: Some(table_id),
                    page: None,
                    occurrences: None,
                });
            }
            if let Some(clipped) = clipped_opt {
                shapes_by_frag[idx].push(clipped);
            }
            idx += 1;
        }
    }
    Ok(TableFragmentBuckets {
        runs: runs_by_frag,
        borders: borders_by_frag,
        fills: fills_by_frag,
        images: images_by_frag,
        shapes: shapes_by_frag,
        warnings: warnings_by_frag,
    })
}

pub(crate) fn clip_shape_vertical(
    shape: &ShapeLayout,
    clip_top: f32,
    clip_bottom: f32,
) -> Result<(Option<ShapeLayout>, bool), DocsightError> {
    if clip_bottom < clip_top {
        return Ok((None, false));
    }
    const EPS: f32 = 0.001;
    if shape.kind == ShapeGeometryKind::Line
        && let Some((x0, y0, x1, y1)) = shape.line_points
    {
        let dy = y1 - y0;
        if dy.abs() <= EPS {
            if y0 < clip_top - EPS || y0 > clip_bottom + EPS {
                return Ok((None, false));
            }
            let clamped_y = y0.clamp(clip_top, clip_bottom);
            let ry0 = shape.rect.y0.clamp(clip_top, clip_bottom);
            let ry1 = shape.rect.y1.clamp(clip_top, clip_bottom).max(ry0 + 0.01);
            return Ok((
                Some(ShapeLayout {
                    rect: Rect::new(shape.rect.x0, ry0, shape.rect.x1, ry1)?,
                    line_points: Some((x0, clamped_y, x1, clamped_y)),
                    ..shape.clone()
                }),
                false,
            ));
        }
        let t_a = (clip_top - y0) / dy;
        let t_b = (clip_bottom - y0) / dy;
        let t_lo = t_a.min(t_b).max(0.0);
        let t_hi = t_a.max(t_b).min(1.0);
        if t_hi <= t_lo + 1e-6 {
            return Ok((None, false));
        }
        let was_clipped = t_lo > 1e-6 || t_hi < 1.0 - 1e-6;
        let cx0 = x0 + (x1 - x0) * t_lo;
        let cy0 = (y0 + dy * t_lo).clamp(clip_top, clip_bottom);
        let cx1 = x0 + (x1 - x0) * t_hi;
        let cy1 = (y0 + dy * t_hi).clamp(clip_top, clip_bottom);
        let min_box = shape.stroke_width_pt.max(0.5);
        let rx0 = cx0.min(cx1);
        let rx1 = cx0.max(cx1).max(rx0 + min_box);
        let ry0 = cy0.min(cy1);
        let ry1 = cy0.max(cy1).max(ry0 + 0.01);
        return Ok((
            Some(ShapeLayout {
                rect: Rect::new(rx0, ry0, rx1, ry1)?,
                line_points: Some((cx0, cy0, cx1, cy1)),
                ..shape.clone()
            }),
            was_clipped,
        ));
    }
    if shape.rect.y1 <= clip_top + EPS || shape.rect.y0 >= clip_bottom - EPS {
        return Ok((None, false));
    }
    let trimmed = shape.rect.y0 < clip_top - EPS || shape.rect.y1 > clip_bottom + EPS;
    if !trimmed {
        return Ok((Some(shape.clone()), false));
    }
    if matches!(
        shape.kind,
        ShapeGeometryKind::RoundRect | ShapeGeometryKind::Ellipse
    ) {
        return Ok((None, true));
    }
    let y0 = shape.rect.y0.max(clip_top);
    let y1 = shape.rect.y1.min(clip_bottom);
    if y1 <= y0 + EPS {
        return Ok((None, true));
    }
    Ok((
        Some(ShapeLayout {
            rect: Rect::new(shape.rect.x0, y0, shape.rect.x1, y1)?,
            ..shape.clone()
        }),
        true,
    ))
}

fn page_position(page: u32) -> Result<usize, DocsightError> {
    let index = page
        .checked_sub(1)
        .ok_or_else(|| DocsightError::MalformedDocument {
            message: "DOCX layout produced page zero".to_owned(),
        })?;
    usize::try_from(index).map_err(|_| DocsightError::ResourceLimit {
        resource: "DOCX layout page index".to_owned(),
        limit: u64::from(u32::MAX),
    })
}

fn page_outside_allocation(page: u32) -> DocsightError {
    DocsightError::MalformedDocument {
        message: format!("DOCX layout page {page} is outside the allocated page set"),
    }
}

fn index_block_refs<'a>(
    block: &'a Block,
    owner: &'a Block,
    map: &mut HashMap<&'a str, (&'a Block, &'a Block)>,
) {
    map.entry(block.source.path.as_str())
        .or_insert((block, owner));
    match &block.content {
        docsight_core::BlockContent::Table(table) => {
            for cell in &table.cells {
                for child in &cell.blocks {
                    index_block_refs(child, owner, map);
                }
            }
        }
        docsight_core::BlockContent::Shape(shape) => {
            for child in &shape.blocks {
                index_block_refs(child, owner, map);
            }
        }
        _ => {}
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
    let mut block_by_path: HashMap<&str, (&Block, &Block)> = HashMap::with_capacity(blocks.len());
    for block in blocks {
        index_block_refs(block, block, &mut block_by_path);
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
            .and_then(|(block, owner)| block.page.or(owner.page));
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
                object: Some(link.id),
                page: None,
                occurrences: None,
            }),
        }
    }
    for comment in comments.iter_mut() {
        let anchor_pair = comment
            .anchor_path
            .as_deref()
            .and_then(|path| block_by_path.get(path).copied());
        let anchor_page = anchor_pair.and_then(|(block, owner)| block.page.or(owner.page));
        comment.page = anchor_page;
        if let (Some(page), Some((anchor_block, owner_block))) = (anchor_page, anchor_pair) {
            let bbox = match anchor_block.bbox.or(owner_block.bbox) {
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
                        object: Some(comment.id),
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
                    )?,
                    kind: OverlayKind::CommentMarker,
                    page,
                    bbox,
                    text: comment.text.clone(),
                    source: comment.source.clone(),
                    subtype: None,
                    author: None,
                    subject: None,
                    modified: None,
                    in_reply_to: None,
                    quad_points: Vec::new(),
                    confidence: None,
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
            id: ObjectId::new("p", digest, path)?,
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
            id: ObjectId::new("cmt", digest, "/word/comments.xml::comment[1]")?,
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
            rotation: 0,
            user_unit: 1.0,
            section_index: Some(1),
            block_ids: vec![block.id],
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
            id: ObjectId::new("hdrp", digest, header_path)?,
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
            id: ObjectId::new("hdrp", digest, footer_path)?,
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
                Ok(Block {
                    id: ObjectId::new("p", digest, &path)?,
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
                })
            })
            .collect::<Result<Vec<_>, DocsightError>>()?;
        let document = Document {
            version: IrVersion::current(),
            id: "doc_multipage".to_owned(),
            sha256: digest.to_owned(),
            format: DocumentFormat::Docx,
            size_bytes: 128,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: vec![Section {
                id: ObjectId::new("sect", digest, "/word/document.xml::body/sectPr[1]")?,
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
                column_widths_pt: None,
                column_spacings_pt: None,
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
                        watermarks: Vec::new(),
                    },
                    SectionHeaderFooter {
                        kind: HeaderFooterKind::Footer,
                        variant: HeaderFooterVariant::Default,
                        part: footer_path.to_owned(),
                        text: "Page [PAGE] of [NUMPAGES]".to_owned(),
                        inherited: false,
                        blocks: vec![footer_block],
                        watermarks: Vec::new(),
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

        let (laid_out, stats) = layout_docx_core(document)?;
        assert_eq!(laid_out.pages.len(), 5);
        assert_eq!(stats.measure_passes, 1);
        assert!(stats.stabilization_passes >= 2);
        assert!(stats.header_hits >= 14);
        assert_eq!(stats.header_misses, 16);
        assert_eq!(stats.header_entries, 1);
        Ok(())
    }

    #[test]
    fn dynamic_page_headers_do_not_grow_cache_across_twenty_pages() -> Result<(), DocsightError> {
        let digest = "223344556677889900aabbccddeeff11223344556677889900aabbccddeeff11";
        let header_path = "/word/header1.xml";
        let header_block = Block {
            id: ObjectId::new("hdrp", digest, header_path)?,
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
                text: "Dynamic [PAGE] / [NUMPAGES]".to_owned(),
                style_id: None,
            }),
        };
        let blocks = (1..=20_u32)
            .map(|index| {
                let path = format!("/word/document.xml::body/p[{index}]");
                Ok(Block {
                    id: ObjectId::new("p", digest, &path)?,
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
                        text: format!("Page content {index}"),
                        style_id: None,
                    }),
                })
            })
            .collect::<Result<Vec<_>, DocsightError>>()?;
        let document = Document {
            version: IrVersion::current(),
            id: "doc_dynamic_headers".to_owned(),
            sha256: digest.to_owned(),
            format: DocumentFormat::Docx,
            size_bytes: 256,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: vec![Section {
                id: ObjectId::new("sect", digest, "/word/document.xml::body/sectPr[1]")?,
                section_index: 1,
                page_width_pt: Some(612.0),
                page_height_pt: Some(792.0),
                margin_top_pt: Some(72.0),
                margin_right_pt: Some(72.0),
                margin_bottom_pt: Some(72.0),
                margin_left_pt: Some(72.0),
                header_text: Some("Dynamic [PAGE] / [NUMPAGES]".to_owned()),
                footer_text: None,
                start: SectionStart::NextPage,
                title_page: false,
                even_and_odd_headers: false,
                header_distance_pt: Some(36.0),
                footer_distance_pt: Some(36.0),
                columns: 1,
                column_spacing_pt: None,
                column_widths_pt: None,
                column_spacings_pt: None,
                gutter_pt: 0.0,
                page_number_start: None,
                page_number_format: None,
                headers_footers: vec![SectionHeaderFooter {
                    kind: HeaderFooterKind::Header,
                    variant: HeaderFooterVariant::Default,
                    part: header_path.to_owned(),
                    text: "Dynamic [PAGE] / [NUMPAGES]".to_owned(),
                    inherited: false,
                    blocks: vec![header_block],
                    watermarks: Vec::new(),
                }],
                last_block_id: None,
            }],
            pages: Vec::new(),
            blocks,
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
        let (laid_out, stats) = layout_docx_core(document)?;
        assert_eq!(laid_out.pages.len(), 20);
        assert_eq!(stats.header_entries, 0);
        assert_eq!(stats.header_hits, 0);
        Ok(())
    }

    #[test]
    fn lazy_session_emit_page_matches_full_layout_byte_for_byte() -> Result<(), DocsightError> {
        let digest = "3344556677889900aabbccddeeff11223344556677889900aabbccddeeff1122";
        let header_path = "/word/header1.xml";
        let header_block = Block {
            id: ObjectId::new("hdrp", digest, header_path)?,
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
                text: "Static [PAGE]".to_owned(),
                style_id: None,
            }),
        };
        let mut cells = Vec::new();
        for row in 0..40_u32 {
            let cell_path = format!("/word/document.xml::body/tbl[1]/tr[{row}]/tc[0]");
            let p_path = format!("{cell_path}/p[1]");
            let text = format!("Row {row} sample table entry with steady width");
            let p = Block {
                id: ObjectId::new("p", digest, &p_path)?,
                kind: docsight_core::BlockKind::Paragraph,
                page: None,
                bbox: None,
                z_index: 0,
                reading_order: 1,
                source: SourceSpan::new(&p_path),
                confidence: 1.0,
                flags: Default::default(),
                format: Default::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: docsight_core::BlockContent::Paragraph(ParagraphBlock {
                    text: text.clone(),
                    style_id: None,
                }),
            };
            cells.push(docsight_core::TableCell {
                id: ObjectId::new("tc", digest, &cell_path)?,
                row,
                column: 0,
                row_span: 1,
                column_span: 1,
                bbox: None,
                page: None,
                continuations: Vec::new(),
                format: Default::default(),
                text,
                blocks: vec![p],
                source: SourceSpan::new(&cell_path),
            });
        }
        let table_block = Block {
            id: ObjectId::new("tbl", digest, "/word/document.xml::body/tbl[1]")?,
            kind: docsight_core::BlockKind::Table,
            page: None,
            bbox: None,
            z_index: 0,
            reading_order: 1,
            source: SourceSpan::new("/word/document.xml::body/tbl[1]"),
            confidence: 1.0,
            flags: Default::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: docsight_core::BlockContent::Table(docsight_core::TableBlock {
                rows: 40,
                columns: 1,
                header_rows: 1,
                column_widths_pt: Some(vec![468.0]),
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
                cells,
            }),
        };
        let document = Document {
            version: IrVersion::current(),
            id: "doc_lazy_session".to_owned(),
            sha256: digest.to_owned(),
            format: DocumentFormat::Docx,
            size_bytes: 512,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: vec![Section {
                id: ObjectId::new("sect", digest, "/word/document.xml::body/sectPr[1]")?,
                section_index: 1,
                page_width_pt: Some(612.0),
                page_height_pt: Some(400.0),
                margin_top_pt: Some(50.0),
                margin_right_pt: Some(72.0),
                margin_bottom_pt: Some(50.0),
                margin_left_pt: Some(72.0),
                header_text: Some("Static [PAGE]".to_owned()),
                footer_text: None,
                start: SectionStart::NextPage,
                title_page: false,
                even_and_odd_headers: false,
                header_distance_pt: Some(20.0),
                footer_distance_pt: Some(20.0),
                columns: 1,
                column_spacing_pt: None,
                column_widths_pt: None,
                column_spacings_pt: None,
                gutter_pt: 0.0,
                page_number_start: None,
                page_number_format: None,
                headers_footers: vec![SectionHeaderFooter {
                    kind: HeaderFooterKind::Header,
                    variant: HeaderFooterVariant::Default,
                    part: header_path.to_owned(),
                    text: "Static [PAGE]".to_owned(),
                    inherited: false,
                    blocks: vec![header_block],
                    watermarks: Vec::new(),
                }],
                last_block_id: None,
            }],
            pages: Vec::new(),
            blocks: vec![table_block],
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
        let full = layout_docx(document.clone())?;
        assert!(full.pages.len() >= 2);
        let mut session = LayoutSession::new(document)?;
        assert_eq!(session.page_count() as usize, full.pages.len());
        let first_repeat_a = session.emit_page(1)?;
        let first_repeat_b = session.emit_page(1)?;
        assert_eq!(first_repeat_a, full.pages[0]);
        assert_eq!(first_repeat_b, full.pages[0]);
        for page_num in 2..=session.page_count() {
            let streamed = session.emit_page(page_num)?;
            assert_eq!(streamed, full.pages[(page_num - 1) as usize]);
        }
        assert_eq!(session.emit_page(1)?, full.pages[0]);
        assert!(session.emit_page(0).is_err());
        assert!(session.emit_page(session.page_count() + 1).is_err());
        Ok(())
    }
}
