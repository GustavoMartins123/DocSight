use crate::geometry::{SectionGeometry, SectionRange};
use crate::layout::MAX_LAYOUT_PAGES;
use crate::measure::{Measured, TextMetrics};
use docsight_core::{
    Diagnostic, DiagnosticSeverity, DocsightError, Document, ObjectId, SectionStart,
};
use std::collections::BTreeSet;
use std::ops::Range;

const MINIMUM_SPLIT_LINES: usize = 2;
const KEEP_CHAIN_FAST_GUARD: f64 = 0.01;

#[derive(Clone, Debug)]
pub(crate) struct PageRecord {
    pub number: u32,
    pub display_number: u32,
    pub section: usize,
    pub sections: BTreeSet<usize>,
    pub geometry: SectionGeometry,
    pub first_of_section: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Fragment {
    pub page: u32,
    pub top: f32,
    pub lines: Range<usize>,
    pub table_slice: Option<(f32, f32)>,
    pub column: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct Placement {
    pub section: usize,
    pub fragments: Vec<Fragment>,
}

pub(crate) struct Pagination {
    pub pages: Vec<PageRecord>,
    pub placements: Vec<Placement>,
    pub warnings: Vec<Diagnostic>,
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
    measured: &'a [Measured],
    keep_chains: &'a [KeepChainInfo],
    pages: Vec<PageRecord>,
    placements: Vec<Placement>,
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
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn paginate(
    document: &Document,
    ranges: &[SectionRange],
    geometries: &[SectionGeometry],
    measured: &[Measured],
    keep_chains: &[KeepChainInfo],
    fonts: &docsight_fonts::FontBook,
    hints: &crate::headers::LayoutHints,
    header_cache: &mut crate::headers::HeaderFooterCache,
) -> Result<Pagination, DocsightError> {
    let mut paginator = Paginator {
        document,
        geometries,
        measured,
        keep_chains,
        pages: Vec::new(),
        placements: Vec::with_capacity(measured.len()),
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
    };
    let last_range = ranges.len().saturating_sub(1);
    for (position, range) in ranges.iter().enumerate() {
        if range.blocks.is_empty() && !(position == last_range && paginator.pages.is_empty()) {
            continue;
        }
        paginator.start_section(range.section)?;
        for index in range.blocks.clone() {
            paginator.place_block(index, range)?;
        }
    }
    Ok(Pagination {
        pages: paginator.pages,
        placements: paginator.placements,
        warnings: paginator.warnings,
    })
}

fn keep_boundary_near(value: f64, boundary: f64) -> bool {
    let scale = value.abs().max(boundary.abs()).max(1.0);
    (value - boundary).abs() <= KEEP_CHAIN_FAST_GUARD * scale
}

pub(crate) fn build_keep_chains(
    document: &Document,
    measured: &[Measured],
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
                    Measured::Text(metrics) => {
                        metrics.leading_height(if document.blocks[end].flags.widow_control {
                            MINIMUM_SPLIT_LINES
                        } else {
                            1
                        }) as f64
                    }
                    Measured::Table(table) => table.height as f64,
                    Measured::Atomic { height } => *height as f64,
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
        let geometry = self.geometries[section];
        let start = self.document.sections[section].start;
        let Some(current) = self.pages.last() else {
            return self.open_page(section, true);
        };
        let current_section = current.section;
        let current_columns = current.geometry.columns;
        let same_page_size = current.geometry.same_page_size(&geometry);
        match start {
            SectionStart::Continuous if !self.pending_break && same_page_size => {
                self.pages
                    .last_mut()
                    .ok_or_else(|| DocsightError::BackendFailure {
                        backend: "docsight-layout".to_owned(),
                        message: "continuous section transition has no current page".to_owned(),
                    })?
                    .sections
                    .insert(section);
                self.cursor = self.cursor.max(geometry.margin_top);
                self.top = geometry.margin_top;
                self.bottom = geometry.content_bottom();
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
                    .ok_or_else(page_limit)?;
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
                .ok_or_else(page_limit),
            None => Ok(1),
        }
    }

    fn open_page(&mut self, section: usize, first_of_section: bool) -> Result<(), DocsightError> {
        let number = u32::try_from(self.pages.len())
            .ok()
            .and_then(|count| count.checked_add(1))
            .filter(|number| *number <= MAX_LAYOUT_PAGES)
            .ok_or_else(page_limit)?;
        let geometry = self.geometries[section];
        let display_number = self.next_display_number(section, first_of_section)?;
        let mut record = PageRecord {
            number,
            display_number,
            section,
            sections: BTreeSet::from([section]),
            geometry,
            first_of_section,
        };
        record.geometry = crate::headers::content_geometry(
            &self.document.sections[section],
            &record,
            self.document,
            self.fonts,
            self.hints,
            self.header_cache,
        )?;
        let geometry = record.geometry;
        self.pages.push(record);
        self.cursor = geometry.margin_top;
        self.top = geometry.margin_top;
        self.bottom = geometry.content_bottom();
        self.has_content = false;
        self.pending_break = false;
        self.column = 0;
        Ok(())
    }

    fn continue_on_new_page(&mut self, section: usize) -> Result<(), DocsightError> {
        let geometry = self.geometries[section];
        if self.column + 1 < geometry.columns {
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
        if self.pending_break || (flags.page_break_before && self.has_content) {
            self.open_page(range.section, false)?;
        }
        if flags.keep_with_next {
            self.apply_keep_chain(index, range)?;
        }
        let fragments = match &measured[index] {
            Measured::Text(metrics) => self.place_text(
                metrics,
                flags.keep_lines,
                flags.widow_control,
                &block.id,
                range,
            )?,
            Measured::Table(table) => self.place_table(table, range)?,
            Measured::Atomic { height } => self.place_atomic(*height, &block.id, range)?,
        };
        self.placements.push(Placement {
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
    ) -> Result<(), DocsightError> {
        let info = &self.keep_chains[index];
        if info.follower_page_break {
            return Ok(());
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
        }
        Ok(())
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
                Measured::Text(metrics) => {
                    metrics.leading_height(if blocks[end].flags.widow_control {
                        MINIMUM_SPLIT_LINES
                    } else {
                        1
                    }) as f64
                }
                Measured::Table(table) => table.height as f64,
                Measured::Atomic { height } => *height as f64,
            };
        }
        height
    }

    fn place_text(
        &mut self,
        metrics: &TextMetrics,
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
                column: self.column,
            });
            start = end;
            self.continue_on_new_page(range.section)?;
        }
    }

    fn place_table(
        &mut self,
        table: &crate::tables::TableMetrics,
        range: &SectionRange,
    ) -> Result<Vec<Fragment>, DocsightError> {
        let mut start = 0.0_f32;
        let mut fragments = Vec::new();
        while start < table.height - 0.001 {
            let limit = start + self.remaining();
            let mut end = table
                .rows
                .iter()
                .copied()
                .rfind(|boundary| *boundary > start + 0.001 && *boundary <= limit + 0.001);
            if table.height <= limit + 0.001 {
                end = Some(table.height);
            }
            if end.is_none() && self.has_content {
                self.continue_on_new_page(range.section)?;
                continue;
            }
            let end = match end {
                Some(end) => end,
                None => table.max_legal_cut(start, limit).ok_or_else(|| {
                    DocsightError::UnsupportedFeature {
                        feature:
                            "DOCX table row has no legal line boundary within the page content area"
                                .to_owned(),
                    }
                })?,
            };
            fragments.push(Fragment {
                page: self.current_page()?,
                top: self.cursor,
                lines: 0..0,
                table_slice: Some((start, end)),
                column: self.column,
            });
            self.cursor += end - start;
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
        object: Some(id.clone()),
        page: Some(page),
        occurrences: None,
    }
}

fn page_limit() -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "layout page count".to_owned(),
        limit: u64::from(MAX_LAYOUT_PAGES),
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
        let make_block = |index: u32, keep_with_next: bool| {
            let path = format!("/word/document.xml::body/p[{index}]");
            Block {
                id: ObjectId::new("p", digest, &path),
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
            }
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
                id: ObjectId::new("sect", digest, "section[1]"),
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
                gutter_pt: 0.0,
                page_number_start: None,
                page_number_format: None,
                headers_footers: Vec::new(),
                last_block_id: None,
            }],
            pages: Vec::new(),
            blocks: vec![
                make_block(1, true),
                make_block(2, true),
                make_block(3, false),
            ],
            resources: Vec::new(),
            links: Vec::new(),
            comments: Vec::new(),
            tracked_changes: TrackedChanges::default(),
            warnings: Vec::new(),
        };
        let measured = vec![
            Measured::Atomic {
                height: 16_777_216.0,
            },
            Measured::Atomic { height: 1.0 },
            Measured::Atomic { height: 1.0 },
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
        };
        assert_eq!(paginator.exact_keep_height(0, &ranges[0]), 16_777_218.0_f64);
        Ok(())
    }
}
