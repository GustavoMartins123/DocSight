use crate::geometry::{SectionGeometry, SectionRange};
#[cfg(test)]
use crate::layout::MAX_LAYOUT_PAGES;
use crate::measure::{BlockSummary, TextSummary, measure_block_summary};
use docsight_core::{
    BlockContent, Diagnostic, DiagnosticSeverity, DocsightError, Document, NoteKind, ObjectId,
    SectionStart,
};
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

const MINIMUM_SPLIT_LINES: usize = 2;
const KEEP_CHAIN_FAST_GUARD: f64 = 0.01;
pub(crate) const FOOTNOTE_SEPARATOR_GAP: f32 = 10.0;

#[derive(Clone, Debug)]
pub(crate) struct PageRecord {
    pub number: u32,
    pub display_number: u32,
    pub section: usize,
    pub sections: BTreeSet<usize>,
    pub geometry: SectionGeometry,
    pub first_of_section: bool,
    pub footnote_area_height: f32,
    pub footnote_indices: Vec<usize>,
}

#[derive(Clone, Debug)]
pub(crate) struct Fragment {
    pub page: u32,
    pub top: f32,
    pub lines: Range<usize>,
    pub table_slice: Option<(f32, f32)>,
    pub table_is_continuation: bool,
    pub column: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct Placement {
    pub section: usize,
    pub fragments: Vec<Fragment>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ContextualSpacing {
    pub zero_before: bool,
    pub zero_after: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FragmentRef {
    pub block_index: usize,
    pub fragment_index: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PaginationAction {
    PlacedInFlow,
    MovedToNextPage,
    SplitAcrossPages,
    ExplicitPageBreak,
    ColumnBreak,
    KeepChainMoved,
    FootnoteReserved,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PaginationRecord {
    pub block_index: usize,
    pub section: usize,
    pub remaining_height_before_pt: f32,
    pub action: PaginationAction,
    pub pages_occupied: Vec<u32>,
    pub warnings: Vec<Diagnostic>,
}

pub(crate) struct PageBreakPlan {
    pub pages: Vec<PageRecord>,
    pub placements: Vec<Option<Placement>>,
    pub page_fragments: Vec<Vec<FragmentRef>>,
    pub contextual_spacing: Vec<ContextualSpacing>,
    pub warnings: Vec<Diagnostic>,
}

fn index_block_paths<'a>(
    block: &'a docsight_core::Block,
    owner: usize,
    map: &mut HashMap<&'a str, usize>,
) {
    map.entry(block.source.path.as_str()).or_insert(owner);
    if let BlockContent::Table(table) = &block.content {
        for cell in &table.cells {
            for child in &cell.blocks {
                index_block_paths(child, owner, map);
            }
        }
    }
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

#[derive(Clone)]
pub(crate) struct KeepChainInfo {
    end: usize,
    fast_height: f64,
    follower_page_break: bool,
}

struct Paginator<'a> {
    document: &'a Document,
    geometries: &'a [SectionGeometry],
    measured: &'a [BlockSummary],
    keep_chains: &'a [KeepChainInfo],
    footnotes_by_anchor: HashMap<usize, Vec<usize>>,
    anchored_footnotes: BTreeSet<usize>,
    pages: Vec<PageRecord>,
    placements: Vec<Option<Placement>>,
    warnings: Vec<Diagnostic>,
    cursor: f32,
    top: f32,
    bottom: f32,
    has_content: bool,
    pending_break: bool,
    column: u32,
    fonts: &'a docsight_fonts::FontBook,
    hints: &'a crate::headers::LayoutHints,
    header_cache: &'a mut crate::headers::HeaderFooterCache,
    max_pages: Option<u32>,
    wrap_scratch: crate::font::WrapScratch,
    causality: Option<&'a mut Vec<PaginationRecord>>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn paginate(
    document: &Document,
    ranges: &[SectionRange],
    geometries: &[SectionGeometry],
    measured: &[BlockSummary],
    keep_chains: &[KeepChainInfo],
    fonts: &docsight_fonts::FontBook,
    hints: &crate::headers::LayoutHints,
    header_cache: &mut crate::headers::HeaderFooterCache,
    max_pages: Option<u32>,
) -> Result<PageBreakPlan, DocsightError> {
    paginate_internal(
        document,
        ranges,
        geometries,
        measured,
        keep_chains,
        fonts,
        hints,
        header_cache,
        max_pages,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn paginate_with_causality(
    document: &Document,
    ranges: &[SectionRange],
    geometries: &[SectionGeometry],
    measured: &[BlockSummary],
    keep_chains: &[KeepChainInfo],
    fonts: &docsight_fonts::FontBook,
    hints: &crate::headers::LayoutHints,
    header_cache: &mut crate::headers::HeaderFooterCache,
    max_pages: Option<u32>,
    causality: &mut Vec<PaginationRecord>,
) -> Result<PageBreakPlan, DocsightError> {
    causality.clear();
    paginate_internal(
        document,
        ranges,
        geometries,
        measured,
        keep_chains,
        fonts,
        hints,
        header_cache,
        max_pages,
        Some(causality),
    )
}

#[allow(clippy::too_many_arguments)]
fn paginate_internal(
    document: &Document,
    ranges: &[SectionRange],
    geometries: &[SectionGeometry],
    measured: &[BlockSummary],
    keep_chains: &[KeepChainInfo],
    fonts: &docsight_fonts::FontBook,
    hints: &crate::headers::LayoutHints,
    header_cache: &mut crate::headers::HeaderFooterCache,
    max_pages: Option<u32>,
    causality: Option<&mut Vec<PaginationRecord>>,
) -> Result<PageBreakPlan, DocsightError> {
    let mut path_to_index: HashMap<&str, usize> = HashMap::with_capacity(document.blocks.len());
    for (index, block) in document.blocks.iter().enumerate() {
        if !matches!(block.content, BlockContent::Note(_)) {
            index_block_paths(block, index, &mut path_to_index);
        }
    }
    let mut footnotes_by_anchor: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut anchored_footnotes: BTreeSet<usize> = BTreeSet::new();
    for (index, block) in document.blocks.iter().enumerate() {
        if let BlockContent::Note(note) = &block.content
            && note.kind == NoteKind::Footnote
            && let Some(anchor_path) = note.anchor_path.as_deref()
            && let Some(&anchor_index) = path_to_index.get(anchor_path)
        {
            footnotes_by_anchor
                .entry(anchor_index)
                .or_default()
                .push(index);
            anchored_footnotes.insert(index);
        }
    }
    let mut paginator = Paginator {
        document,
        geometries,
        measured,
        keep_chains,
        footnotes_by_anchor,
        anchored_footnotes,
        pages: Vec::new(),
        placements: vec![None; measured.len()],
        warnings: Vec::new(),
        cursor: 0.0,
        top: 0.0,
        bottom: 0.0,
        has_content: false,
        pending_break: false,
        column: 0,
        fonts,
        hints,
        header_cache,
        max_pages,
        wrap_scratch: crate::font::WrapScratch::default(),
        causality,
    };
    let last_range = ranges.len().saturating_sub(1);
    for (position, range) in ranges.iter().enumerate() {
        if range.blocks.is_empty() && !(position == last_range && paginator.pages.is_empty()) {
            continue;
        }
        paginator.start_section(range.section)?;
        for index in range.blocks.clone() {
            if paginator.anchored_footnotes.contains(&index) {
                continue;
            }
            paginator.place_block(index, range)?;
        }
    }
    let mut page_fragments = vec![Vec::new(); paginator.pages.len()];
    for (block_index, placement) in paginator.placements.iter().enumerate() {
        let Some(placement) = placement else {
            continue;
        };
        for (fragment_index, fragment) in placement.fragments.iter().enumerate() {
            let page_idx =
                fragment
                    .page
                    .checked_sub(1)
                    .ok_or_else(|| DocsightError::MalformedDocument {
                        message: "DOCX layout produced page zero".to_owned(),
                    })? as usize;
            if let Some(list) = page_fragments.get_mut(page_idx) {
                list.push(FragmentRef {
                    block_index,
                    fragment_index,
                });
            }
        }
    }
    Ok(PageBreakPlan {
        pages: paginator.pages,
        placements: paginator.placements,
        page_fragments,
        contextual_spacing: Vec::new(),
        warnings: paginator.warnings,
    })
}

fn keep_boundary_near(value: f64, boundary: f64) -> bool {
    let scale = value.abs().max(boundary.abs()).max(1.0);
    (value - boundary).abs() <= KEEP_CHAIN_FAST_GUARD * scale
}

pub(crate) fn build_keep_chains(
    document: &Document,
    measured: &[BlockSummary],
    ranges: &[SectionRange],
) -> Vec<KeepChainInfo> {
    let mut infos = vec![
        KeepChainInfo {
            end: 0,
            fast_height: 0.0,
            follower_page_break: false,
        };
        measured.len()
    ];
    let mut chain_sum = vec![0.0_f64; measured.len()];
    for range in ranges {
        for index in (range.blocks.start..range.blocks.end).rev() {
            if !document.blocks[index].flags.keep_with_next {
                infos[index].end = index;
                continue;
            }
            let next = index.saturating_add(1);
            let next_is_keep =
                next < range.blocks.end && document.blocks[next].flags.keep_with_next;
            let end = if next_is_keep { infos[next].end } else { next };
            let successor = if next_is_keep { chain_sum[next] } else { 0.0 };
            let chain_total = measured[index].full_height() as f64 + successor;
            chain_sum[index] = chain_total;
            let follower_page_break =
                end < range.blocks.end && document.blocks[end].flags.page_break_before;
            let mut total = chain_total;
            if !follower_page_break && end < range.blocks.end {
                total += match &measured[end] {
                    BlockSummary::Text(metrics) => {
                        metrics.leading_height(if document.blocks[end].flags.widow_control {
                            MINIMUM_SPLIT_LINES
                        } else {
                            1
                        }) as f64
                    }
                    BlockSummary::Table(table) => table.height as f64,
                    BlockSummary::Atomic { height } => *height as f64,
                };
            }
            infos[index] = KeepChainInfo {
                end,
                fast_height: total,
                follower_page_break,
            };
        }
    }
    infos
}

impl Paginator<'_> {
    fn start_section(&mut self, section: usize) -> Result<(), DocsightError> {
        let geometry = &self.geometries[section];
        let start = self.document.sections[section].start;
        let Some(current) = self.pages.last() else {
            return self.open_page(section, true);
        };
        let current_section = current.section;
        let current_columns = current.geometry.columns;
        let same_page_size = current.geometry.same_page_size(geometry);
        match start {
            SectionStart::Continuous if !self.pending_break && same_page_size => {
                let page_record =
                    self.pages
                        .last_mut()
                        .ok_or_else(|| DocsightError::BackendFailure {
                            backend: "docsight-layout".to_owned(),
                            message: "continuous section transition has no current page".to_owned(),
                        })?;
                page_record.sections.insert(section);
                self.cursor = self.cursor.max(geometry.margin_top);
                self.top = geometry.margin_top;
                self.bottom = geometry.content_bottom() - page_record.footnote_area_height;
                if geometry.columns < current_columns || self.column >= geometry.columns {
                    self.column = 0;
                }
                Ok(())
            }
            SectionStart::EvenPage | SectionStart::OddPage => {
                let wants_even = start == SectionStart::EvenPage;
                let next_physical = u32::try_from(self.pages.len())
                    .ok()
                    .and_then(|count| count.checked_add(1))
                    .ok_or_else(|| page_limit(self.max_pages))?;
                if next_physical.is_multiple_of(2) != wants_even {
                    self.open_page(current_section, false)?;
                }
                self.open_page(section, true)
            }
            SectionStart::NextColumn => {
                if self.column + 1 < geometry.columns && same_page_size {
                    if let Some(current) = self.pages.last_mut() {
                        current.sections.insert(section);
                    }
                    self.continue_on_new_page(section)
                } else {
                    self.open_page(section, true)
                }
            }
            SectionStart::NextPage | SectionStart::Continuous => self.open_page(section, true),
        }
    }

    fn next_display_number(
        &self,
        section: usize,
        first_of_section: bool,
    ) -> Result<u32, DocsightError> {
        if first_of_section && let Some(start) = self.document.sections[section].page_number_start {
            return Ok(start);
        }
        match self.pages.last() {
            Some(previous) => previous
                .display_number
                .checked_add(1)
                .ok_or_else(|| page_limit(self.max_pages)),
            None => Ok(1),
        }
    }

    fn open_page(&mut self, section: usize, first_of_section: bool) -> Result<(), DocsightError> {
        let number = u32::try_from(self.pages.len())
            .ok()
            .and_then(|count| count.checked_add(1))
            .filter(|number| self.max_pages.is_none_or(|cap| *number <= cap))
            .ok_or_else(|| page_limit(self.max_pages))?;
        let geometry = self.geometries[section].clone();
        let display_number = self.next_display_number(section, first_of_section)?;
        let mut record = PageRecord {
            number,
            display_number,
            section,
            sections: BTreeSet::from([section]),
            geometry,
            first_of_section,
            footnote_area_height: 0.0,
            footnote_indices: Vec::new(),
        };
        record.geometry = crate::headers::content_geometry(
            &self.document.sections[section],
            &record,
            self.document,
            self.fonts,
            self.hints,
            self.header_cache,
        )?;
        let top = record.geometry.margin_top;
        let bottom = record.geometry.content_bottom();
        self.pages.push(record);
        self.cursor = top;
        self.top = top;
        self.bottom = bottom;
        self.has_content = false;
        self.pending_break = false;
        self.column = 0;
        Ok(())
    }

    fn continue_on_new_page(&mut self, section: usize) -> Result<(), DocsightError> {
        let columns = self.geometries[section].columns;
        if self.column + 1 < columns {
            self.column += 1;
            self.cursor = self.top;
            self.has_content = false;
            return Ok(());
        }
        self.open_page(section, false)
    }

    fn current_page(&self) -> Result<u32, DocsightError> {
        self.pages
            .last()
            .map(|page| page.number)
            .ok_or_else(|| DocsightError::BackendFailure {
                backend: "docsight-layout".to_owned(),
                message: "pagination placed content before opening a page".to_owned(),
            })
    }

    fn remaining(&self) -> f32 {
        self.bottom - self.cursor
    }

    fn content_height(&self) -> f32 {
        self.bottom - self.top
    }

    fn place_block(&mut self, index: usize, range: &SectionRange) -> Result<(), DocsightError> {
        let document = self.document;
        let measured = self.measured;
        let block = &document.blocks[index];
        let flags = block.flags;
        let record_causality = self.causality.is_some();
        let page_before = self.current_page()?;
        let column_before = self.column;
        let remaining_before = self.remaining();
        let warnings_start = self.warnings.len();
        let explicit_page_break =
            self.pending_break || (flags.page_break_before && self.has_content);
        if explicit_page_break {
            self.open_page(range.section, false)?;
        }
        let mut keep_chain_moved = false;
        if flags.keep_with_next {
            keep_chain_moved = self.apply_keep_chain(index, range)?;
        }
        let fn_indices = self.footnotes_by_anchor.get(&index).cloned();
        let col0_w = self.geometries[range.section].column_width(0);
        let current_col_w = self.geometries[range.section].column_width(self.column);
        let remeasured_block = if self.column > 0 && (current_col_w - col0_w).abs() > 0.001 {
            let col_geom = single_column_geometry(&self.geometries[range.section], current_col_w);
            Some(measure_block_summary(
                block,
                &col_geom,
                &document.styles,
                &document.resources,
                self.fonts,
                &document.font_table,
                &mut self.wrap_scratch,
            )?)
        } else {
            None
        };
        let active_measured = remeasured_block.as_ref().unwrap_or(&measured[index]);
        let anchor_min = match active_measured {
            BlockSummary::Text(metrics) => metrics.leading_height(if flags.widow_control {
                MINIMUM_SPLIT_LINES.min(metrics.line_count())
            } else {
                1
            }),
            BlockSummary::Table(table) => table.rows.get(1).copied().unwrap_or(table.height),
            BlockSummary::Atomic { height } => *height,
        };
        let mut fn_overflow = false;
        let mut reserve_delta = 0.0_f32;
        struct FootnotePlan {
            delta: f32,
            heights: Vec<(usize, f32)>,
            overflow: bool,
        }
        let measure_footnotes_for_current_page = |paginator: &mut Paginator<'_>,
                                                  indices: &[usize]|
         -> Result<FootnotePlan, DocsightError> {
            let target_geom = paginator
                .pages
                .last()
                .map_or(&paginator.geometries[range.section], |page| &page.geometry);
            let fn_geom = single_column_geometry(target_geom, target_geom.full_content_width());
            let current_has_fn = paginator
                .pages
                .last()
                .is_some_and(|page| !page.footnote_indices.is_empty());
            let mut sum = if current_has_fn {
                0.0
            } else {
                FOOTNOTE_SEPARATOR_GAP
            };
            let mut heights = Vec::with_capacity(indices.len());
            for &fn_idx in indices {
                let rm = measure_block_summary(
                    &document.blocks[fn_idx],
                    &fn_geom,
                    &document.styles,
                    &document.resources,
                    paginator.fonts,
                    &document.font_table,
                    &mut paginator.wrap_scratch,
                )?;
                let h = rm.full_height();
                sum += h;
                heights.push((fn_idx, h));
            }
            let max_page_h = target_geom.content_height().max(0.0);
            let existing_fn_h = paginator
                .pages
                .last()
                .map_or(0.0, |page| page.footnote_area_height);
            let allowed_for_fn = (max_page_h - existing_fn_h).max(0.0);
            let allowed_with_body = (allowed_for_fn - anchor_min).max(0.0);
            let overflow = sum > allowed_for_fn + 0.001 || sum > allowed_with_body + 0.001;
            Ok(FootnotePlan {
                delta: sum.min(allowed_with_body),
                heights,
                overflow,
            })
        };
        let mut pending_fn_heights: Vec<(usize, f32)> = Vec::new();
        if let Some(indices) = &fn_indices {
            let plan = measure_footnotes_for_current_page(self, indices)?;
            pending_fn_heights = plan.heights;
            reserve_delta = plan.delta;
            fn_overflow = plan.overflow;
            if reserve_delta > 0.0 && self.has_content {
                let needed = if flags.keep_lines {
                    active_measured.full_height()
                } else {
                    anchor_min
                };
                if self.remaining() < anchor_min + reserve_delta
                    || (flags.keep_lines
                        && self.remaining() < needed + reserve_delta
                        && needed + reserve_delta <= self.content_height())
                {
                    self.continue_on_new_page(range.section)?;
                    let plan = measure_footnotes_for_current_page(self, indices)?;
                    pending_fn_heights = plan.heights;
                    reserve_delta = plan.delta;
                    fn_overflow = plan.overflow;
                }
            }
        }
        let pre_reserve_page = self.current_page()?;
        let saved_bottom = self.bottom;
        let saved_cursor = self.cursor;
        let saved_top = self.top;
        let saved_has_content = self.has_content;
        let saved_pending_break = self.pending_break;
        let saved_column = self.column;
        let saved_warnings_len = self.warnings.len();
        if reserve_delta > 0.0 {
            self.bottom = (self.bottom - reserve_delta).max(self.top);
        }
        let cant_split_rows = match &block.content {
            BlockContent::Table(table) => table.cant_split_rows.as_slice(),
            _ => &[],
        };
        let mut fragments = match active_measured {
            BlockSummary::Text(metrics) => self.place_text(
                metrics,
                flags.keep_lines,
                flags.widow_control,
                &block.id,
                range,
            )?,
            BlockSummary::Table(table) => {
                self.place_table(table, cant_split_rows, &block.id, range)?
            }
            BlockSummary::Atomic { height } => self.place_atomic(*height, &block.id, range)?,
        };
        if let Some(indices) = &fn_indices
            && let Some(first_fragment) = fragments.first()
            && first_fragment.page != pre_reserve_page
        {
            self.warnings.truncate(saved_warnings_len);
            self.cursor = saved_cursor;
            self.top = saved_top;
            self.bottom = saved_bottom;
            self.has_content = saved_has_content;
            self.pending_break = saved_pending_break;
            self.column = saved_column;
            if self.pages.len() > pre_reserve_page as usize {
                self.pages.truncate(pre_reserve_page as usize);
            }
            self.continue_on_new_page(range.section)?;
            let plan = measure_footnotes_for_current_page(self, indices)?;
            pending_fn_heights = plan.heights;
            reserve_delta = plan.delta;
            fn_overflow = plan.overflow;
            if reserve_delta > 0.0 {
                self.bottom = (self.bottom - reserve_delta).max(self.top);
            }
            fragments = match active_measured {
                BlockSummary::Text(metrics) => self.place_text(
                    metrics,
                    flags.keep_lines,
                    flags.widow_control,
                    &block.id,
                    range,
                )?,
                BlockSummary::Table(table) => {
                    self.place_table(table, cant_split_rows, &block.id, range)?
                }
                BlockSummary::Atomic { height } => self.place_atomic(*height, &block.id, range)?,
            };
        }
        if let (Some(_indices), Some(first_fragment)) = (fn_indices, fragments.first()) {
            let target_page_idx = first_fragment.page.saturating_sub(1) as usize;
            let page_count = self.pages.len();
            if let Some(page_record) = self.pages.get_mut(target_page_idx) {
                let mut raw_reserve = if page_record.footnote_indices.is_empty() {
                    FOOTNOTE_SEPARATOR_GAP
                } else {
                    0.0
                };
                for (fn_idx, fn_height) in pending_fn_heights {
                    raw_reserve += fn_height;
                    page_record.footnote_indices.push(fn_idx);
                }
                let max_h = page_record.geometry.content_height().max(0.0);
                let next_total = page_record.footnote_area_height + raw_reserve;
                if next_total > max_h + 0.001 {
                    fn_overflow = true;
                }
                page_record.footnote_area_height = next_total.min(max_h);
                if target_page_idx + 1 == page_count {
                    self.bottom = (page_record.geometry.content_bottom()
                        - page_record.footnote_area_height)
                        .max(self.top);
                }
            } else {
                self.bottom = saved_bottom;
            }
            if fn_overflow {
                self.warnings.push(object_warning(
                    "DOCX_FOOTNOTE_OVERFLOW",
                    &block.id,
                    first_fragment.page,
                    format!(
                        "footnotes anchored to block {} exceed available page height on page {}",
                        block.id, first_fragment.page
                    ),
                    "footnote placement was clamped to the page margins",
                ));
            }
        } else if reserve_delta > 0.0 && self.current_page()? == pre_reserve_page {
            self.bottom = saved_bottom;
        }
        if record_causality && let Some(records) = self.causality.as_deref_mut() {
            let mut pages_occupied = Vec::new();
            for fragment in &fragments {
                if pages_occupied.last().copied() != Some(fragment.page) {
                    pages_occupied.push(fragment.page);
                }
            }
            let first_page = fragments.first().map_or(page_before, |f| f.page);
            let first_col = fragments.first().map_or(column_before, |f| f.column);
            let action = if pages_occupied.len() > 1 {
                PaginationAction::SplitAcrossPages
            } else if explicit_page_break {
                PaginationAction::ExplicitPageBreak
            } else if keep_chain_moved {
                PaginationAction::KeepChainMoved
            } else if first_page == page_before && first_col > column_before {
                PaginationAction::ColumnBreak
            } else if first_page > page_before {
                PaginationAction::MovedToNextPage
            } else if reserve_delta > 0.0 {
                PaginationAction::FootnoteReserved
            } else {
                PaginationAction::PlacedInFlow
            };
            let warnings = self
                .warnings
                .get(warnings_start..)
                .map(<[Diagnostic]>::to_vec)
                .unwrap_or_default();
            records.push(PaginationRecord {
                block_index: index,
                section: range.section,
                remaining_height_before_pt: remaining_before,
                action,
                pages_occupied,
                warnings,
            });
        }
        self.placements[index] = Some(Placement {
            section: range.section,
            fragments,
        });
        if flags.break_after {
            self.pending_break = true;
        }
        Ok(())
    }

    fn apply_keep_chain(
        &mut self,
        index: usize,
        range: &SectionRange,
    ) -> Result<bool, DocsightError> {
        let info = &self.keep_chains[index];
        if info.follower_page_break {
            return Ok(false);
        }
        let mut height = info.fast_height;
        let remaining = self.remaining() as f64;
        let content_height = self.content_height() as f64;
        if self.has_content
            && (!height.is_finite()
                || keep_boundary_near(height, remaining)
                || keep_boundary_near(height, content_height))
        {
            height = self.exact_keep_height(index, range);
        }
        if self.has_content && height > remaining && height <= content_height {
            self.continue_on_new_page(range.section)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn exact_keep_height(&self, index: usize, range: &SectionRange) -> f64 {
        let blocks = &self.document.blocks;
        let end = self.keep_chains[index].end;
        let mut height = 0.0_f64;
        let mut next = index;
        while next < end {
            height += self.measured[next].full_height() as f64;
            next += 1;
        }
        if end < range.blocks.end {
            height += match &self.measured[end] {
                BlockSummary::Text(metrics) => {
                    metrics.leading_height(if blocks[end].flags.widow_control {
                        MINIMUM_SPLIT_LINES
                    } else {
                        1
                    }) as f64
                }
                BlockSummary::Table(table) => table.height as f64,
                BlockSummary::Atomic { height } => *height as f64,
            };
        }
        height
    }

    fn place_text(
        &mut self,
        metrics: &TextSummary,
        keep_lines: bool,
        widow_control: bool,
        id: &ObjectId,
        range: &SectionRange,
    ) -> Result<Vec<Fragment>, DocsightError> {
        let total = metrics.line_count();
        let full_height = metrics.full_height();
        if keep_lines
            && self.has_content
            && full_height > self.remaining()
            && full_height <= self.content_height()
        {
            self.continue_on_new_page(range.section)?;
        }
        let mut fragments = Vec::new();
        let mut start = 0_usize;
        loop {
            let before = if start == 0 {
                metrics.space_before
            } else {
                0.0
            };
            let fitting = metrics.lines_fitting(start, self.remaining() - before);
            let rest = total - start;
            if fitting >= rest {
                fragments.push(Fragment {
                    page: self.current_page()?,
                    top: self.cursor,
                    lines: start..total,
                    table_slice: None,
                    table_is_continuation: false,
                    column: self.column,
                });
                self.cursor += metrics.fragment_height(&(start..total));
                self.has_content = true;
                return Ok(fragments);
            }
            let mut split = fitting;
            if widow_control {
                split = split.min(rest.saturating_sub(MINIMUM_SPLIT_LINES));
                if split < MINIMUM_SPLIT_LINES {
                    split = 0;
                }
            }
            if split == 0 {
                if self.has_content {
                    self.continue_on_new_page(range.section)?;
                    continue;
                }
                split = fitting.clamp(1, rest);
                let page = self.current_page()?;
                if fitting == 0 {
                    self.warnings.push(object_warning(
                        "DOCX_BLOCK_TALLER_THAN_PAGE",
                        id,
                        page,
                        format!("a line of block {id} is taller than the content area and overflows the page"),
                        "the line geometry extends beyond the page bottom edge",
                    ));
                } else {
                    self.warnings.push(object_warning(
                        "DOCX_WIDOW_CONTROL_RELAXED",
                        id,
                        page,
                        format!(
                            "block {id} cannot keep two lines on each side of the page break on page {page}"
                        ),
                        "the page break leaves fewer lines than widow and orphan control requires",
                    ));
                }
                if split >= rest {
                    fragments.push(Fragment {
                        page,
                        top: self.cursor,
                        lines: start..total,
                        table_slice: None,
                        table_is_continuation: false,
                        column: self.column,
                    });
                    self.cursor += metrics.fragment_height(&(start..total));
                    self.has_content = true;
                    return Ok(fragments);
                }
            }
            let end = start + split;
            fragments.push(Fragment {
                page: self.current_page()?,
                top: self.cursor,
                lines: start..end,
                table_slice: None,
                table_is_continuation: false,
                column: self.column,
            });
            start = end;
            self.continue_on_new_page(range.section)?;
        }
    }

    fn place_table(
        &mut self,
        table: &crate::tables::TableSummary,
        cant_split_rows: &[u32],
        id: &ObjectId,
        range: &SectionRange,
    ) -> Result<Vec<Fragment>, DocsightError> {
        let mut start = 0.0_f32;
        let mut fragments = Vec::new();
        while start < table.height - 0.001 {
            let has_body_after_header =
                table.header_height > 0.0 && table.header_height < table.height - 0.001;
            let is_continuation = start >= table.header_height - 0.001
                && start > 0.001
                && table.header_height > 0.0
                && self.content_height() > table.header_height + 0.001;
            let repeat_h = if is_continuation {
                table.header_height
            } else {
                0.0
            };
            let avail = (self.remaining() - repeat_h).max(0.0);
            let limit = start + avail;
            let mut end = table
                .rows
                .iter()
                .copied()
                .rfind(|boundary| *boundary > start + 0.001 && *boundary <= limit + 0.001);
            if table.height <= limit + 0.001 {
                end = Some(table.height);
            }
            let header_orphaned_on_used_page = self.has_content
                && has_body_after_header
                && start < table.header_height - 0.001
                && end.is_some_and(|e| e <= table.header_height + 0.001);
            if (end.is_none() || header_orphaned_on_used_page) && self.has_content {
                self.continue_on_new_page(range.section)?;
                continue;
            }
            let end = match end {
                Some(end) => end,
                None => {
                    let row_idx = table
                        .rows
                        .partition_point(|boundary| *boundary <= start + 0.001)
                        .saturating_sub(1);
                    if cant_split_rows.contains(&(row_idx as u32)) {
                        let page = self.current_page()?;
                        self.warnings.push(object_warning(
                            "DOCX_BLOCK_TALLER_THAN_PAGE",
                            id,
                            page,
                            format!(
                                "table {id} row {} has cantSplit but exceeds page content height",
                                row_idx + 1
                            ),
                            "the oversized row was split at a legal line boundary to stay bounded",
                        ));
                    }
                    table.max_legal_cut(start, limit).ok_or_else(|| {
                        DocsightError::UnsupportedFeature {
                            feature:
                                "DOCX table row has no legal line boundary within the page content area"
                                    .to_owned(),
                        }
                    })?
                }
            };
            fragments.push(Fragment {
                page: self.current_page()?,
                top: self.cursor,
                lines: 0..0,
                table_slice: Some((start, end)),
                table_is_continuation: is_continuation,
                column: self.column,
            });
            self.cursor += repeat_h + (end - start);
            self.has_content = true;
            start = end;
            if start < table.height - 0.001 {
                self.continue_on_new_page(range.section)?;
            }
        }
        Ok(fragments)
    }

    fn place_atomic(
        &mut self,
        height: f32,
        id: &ObjectId,
        range: &SectionRange,
    ) -> Result<Vec<Fragment>, DocsightError> {
        if self.has_content && height > self.remaining() {
            self.continue_on_new_page(range.section)?;
        }
        let page = self.current_page()?;
        if height > self.content_height() {
            self.warnings.push(object_warning(
                "DOCX_BLOCK_TALLER_THAN_PAGE",
                id,
                page,
                format!("block {id} is taller than the content area and overflows the page"),
                "the block geometry extends beyond the page bottom edge",
            ));
        }
        let fragment = Fragment {
            page,
            top: self.cursor,
            lines: 0..0,
            table_slice: None,
            table_is_continuation: false,
            column: self.column,
        };
        self.cursor += height;
        self.has_content = true;
        Ok(vec![fragment])
    }
}

fn object_warning(
    code: &str,
    id: &ObjectId,
    page: u32,
    message: String,
    effect: &str,
) -> Diagnostic {
    Diagnostic {
        code: code.to_owned(),
        severity: DiagnosticSeverity::Warning,
        message,
        effect: effect.to_owned(),
        object: Some(*id),
        page: Some(page),
        occurrences: None,
    }
}

fn page_limit(max_pages: Option<u32>) -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "layout page count".to_owned(),
        limit: u64::from(max_pages.unwrap_or(u32::MAX)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use docsight_core::{
        Block, BlockContent, BlockKind, DocumentFormat, DocumentMetadata, IrVersion, LayoutFlags,
        ParagraphBlock, Section, SectionStart, SourceSpan, TrackedChanges,
    };

    #[test]
    fn keep_chain_math_uses_f64_without_f32_rounding_drift() -> Result<(), DocsightError> {
        let digest = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let make_block = |index: u32, keep_with_next: bool| -> Result<Block, DocsightError> {
            let path = format!("/word/document.xml::body/p[{index}]");
            Ok(Block {
                id: ObjectId::new("p", digest, &path)?,
                kind: BlockKind::Paragraph,
                page: None,
                bbox: None,
                z_index: 0,
                reading_order: index,
                source: SourceSpan::new(path),
                confidence: 1.0,
                flags: LayoutFlags {
                    keep_with_next,
                    ..Default::default()
                },
                format: Default::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Paragraph(ParagraphBlock {
                    text: "Sample".to_owned(),
                    style_id: None,
                }),
            })
        };
        let document = Document {
            version: IrVersion::current(),
            id: "doc_test".to_owned(),
            sha256: digest.to_owned(),
            format: DocumentFormat::Docx,
            size_bytes: 1,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: vec![Section {
                id: ObjectId::new("sect", digest, "section[1]")?,
                section_index: 1,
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
                headers_footers: Vec::new(),
                last_block_id: None,
            }],
            pages: Vec::new(),
            blocks: vec![
                make_block(1, true)?,
                make_block(2, true)?,
                make_block(3, false)?,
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
        let measured = vec![
            BlockSummary::Atomic {
                height: 16_777_216.0,
            },
            BlockSummary::Atomic { height: 1.0 },
            BlockSummary::Atomic { height: 1.0 },
        ];
        let ranges = vec![SectionRange {
            section: 0,
            blocks: 0..3,
        }];
        let keep_chains = build_keep_chains(&document, &measured, &ranges);
        assert_eq!(keep_chains[0].fast_height, 16_777_218.0_f64);
        let fonts = docsight_fonts::FontBook::normalized()?;
        let hints = crate::headers::LayoutHints {
            total: 1,
            sections: vec![1],
        };
        let mut header_cache = crate::headers::HeaderFooterCache::default();
        let paginator = Paginator {
            document: &document,
            geometries: &[],
            measured: &measured,
            keep_chains: &keep_chains,
            footnotes_by_anchor: HashMap::new(),
            anchored_footnotes: BTreeSet::new(),
            pages: Vec::new(),
            placements: Vec::new(),
            warnings: Vec::new(),
            cursor: 0.0,
            top: 0.0,
            bottom: 0.0,
            has_content: false,
            pending_break: false,
            column: 0,
            fonts: &fonts,
            hints: &hints,
            header_cache: &mut header_cache,
            max_pages: Some(MAX_LAYOUT_PAGES),
            wrap_scratch: crate::font::WrapScratch::default(),
            causality: None,
        };
        assert_eq!(paginator.exact_keep_height(0, &ranges[0]), 16_777_218.0_f64);
        Ok(())
    }
}
