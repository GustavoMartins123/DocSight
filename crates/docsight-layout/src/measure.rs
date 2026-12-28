use crate::font::WrappedLine;
use crate::geometry::SectionGeometry;
use crate::layout::{BorderLayout, ImageLayout, ShapeGeometryKind, ShapeLayout, TextRunLayout};
use docsight_core::{
    Block, BlockContent, Diagnostic, DiagnosticSeverity, DocsightError, FontDeclaration, InlineRun,
    NoteKind, ObjectId, ParagraphFormat, Rect, Resource, Style, TabAlignment, TabStop,
    TextAlignment,
};
use docsight_fonts::{DEFAULT_FAMILY, FontBook};
use std::ops::Range;

const BODY_COLOR: u32 = 0xFF000000;
const NOTE_COLOR: u32 = 0xFF404040;

#[derive(Clone, Debug)]
pub(crate) struct TextLine {
    pub text: String,
    pub x: f32,
    pub width: f32,
    pub start_char: usize,
    pub runs: Vec<docsight_core::InlineRun>,
    pub height: f32,
    pub justify: bool,
    pub line_limit: f32,
    pub ends_with_hard_break: bool,
    pub base_rtl: bool,
    pub tab_stops: Vec<TabStop>,
    pub line_origin_x: f32,
}

#[derive(Clone, Debug)]
pub(crate) struct Marker {
    pub text: String,
    pub x: f32,
    pub width: f32,
    pub format: docsight_core::RunFormat,
}

#[derive(Clone, Debug)]
pub(crate) struct TextMetrics {
    pub font_size: f32,
    pub bold: bool,
    pub italic: bool,
    pub font_family: String,
    pub color_argb: u32,
    pub line_height: f32,
    pub space_before: f32,
    pub space_after: f32,
    pub lines: Vec<TextLine>,
    pub marker: Option<Marker>,
}

#[derive(Clone, Debug)]
pub(crate) enum LineHeights {
    Uniform { count: usize, height: f32 },
    PerLine(Vec<f32>),
}

impl LineHeights {
    fn len(&self) -> usize {
        match self {
            Self::Uniform { count, .. } => *count,
            Self::PerLine(heights) => heights.len(),
        }
    }

    fn sum_range(&self, lines: &Range<usize>) -> f32 {
        match self {
            Self::Uniform { height, .. } => {
                let len = lines.end.saturating_sub(lines.start);
                height * len as f32
            }
            Self::PerLine(heights) => heights[lines.clone()].iter().sum(),
        }
    }

    fn lines_fitting(&self, start: usize, available: f32) -> usize {
        match self {
            Self::Uniform { count, height } => {
                let mut total = 0.0_f32;
                let mut fit = 0_usize;
                for _ in start..*count {
                    total += *height;
                    if total <= available + 0.001 {
                        fit += 1;
                    } else {
                        break;
                    }
                }
                fit
            }
            Self::PerLine(heights) => {
                let mut total = 0.0_f32;
                heights[start..]
                    .iter()
                    .take_while(|height| {
                        total += **height;
                        total <= available + 0.001
                    })
                    .count()
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TextSummary {
    pub space_before: f32,
    pub space_after: f32,
    pub line_heights: LineHeights,
}

impl TextSummary {
    pub fn line_count(&self) -> usize {
        self.line_heights.len()
    }

    pub fn fragment_height(&self, lines: &Range<usize>) -> f32 {
        let before = if lines.start == 0 {
            self.space_before
        } else {
            0.0
        };
        let after = if lines.end == self.line_count() {
            self.space_after
        } else {
            0.0
        };
        (before + self.line_heights.sum_range(lines) + after).max(1.0)
    }

    pub fn full_height(&self) -> f32 {
        self.fragment_height(&(0..self.line_count()))
    }

    pub fn leading_height(&self, minimum_lines: usize) -> f32 {
        let end = minimum_lines.min(self.line_count());
        self.space_before + self.line_heights.sum_range(&(0..end))
    }

    pub fn lines_fitting(&self, start: usize, available: f32) -> usize {
        self.line_heights.lines_fitting(start, available)
    }
}

#[derive(Clone, Debug)]
pub(crate) enum BlockSummary {
    Text(TextSummary),
    Table(crate::tables::TableSummary),
    Atomic { height: f32 },
}

impl BlockSummary {
    pub fn full_height(&self) -> f32 {
        match self {
            Self::Text(summary) => summary.full_height(),
            Self::Table(summary) => summary.height,
            Self::Atomic { height } => *height,
        }
    }
}

pub(crate) fn measure_block_summary(
    block: &Block,
    geometry: &SectionGeometry,
    styles: &[Style],
    resources: &[Resource],
    fonts: &FontBook,
    font_table: &[FontDeclaration],
    wrap_scratch: &mut crate::font::WrapScratch,
) -> Result<BlockSummary, DocsightError> {
    let content_width = geometry.content_width();
    if !block.inline_runs.is_empty() {
        let metrics = rich_text(block, geometry, styles, fonts, font_table)?;
        return Ok(BlockSummary::Text(text_summary_from_metrics(&metrics)));
    }
    match &block.content {
        BlockContent::Paragraph(paragraph) => {
            let style = find_style(styles, paragraph.style_id.as_deref());
            let font_size = style.and_then(|value| value.font_size_pt).unwrap_or(11.0);
            let spacing = ParagraphSpacing {
                line_height: (font_size * 1.27).max(font_size + 2.0),
                space_before: 0.0,
                space_after: 4.0,
            };
            let bold = style.and_then(|value| value.bold).unwrap_or(false);
            let italic = style.and_then(|value| value.italic).unwrap_or(false);
            let font_family = style
                .and_then(|value| value.font_family.as_deref())
                .unwrap_or(DEFAULT_FAMILY);
            Ok(BlockSummary::Text(formatted_text_summary(
                &paragraph.text,
                &block.format,
                font_family,
                font_size,
                bold,
                italic,
                spacing,
                content_width,
                fonts,
                wrap_scratch,
            )?))
        }
        BlockContent::Heading(heading) => {
            let (default_font_size, default_line_height, space_before, space_after) =
                match heading.level {
                    1 => (16.0_f32, 20.0_f32, 10.0_f32, 5.0_f32),
                    2 => (13.0_f32, 17.0_f32, 8.0_f32, 4.0_f32),
                    _ => (12.0_f32, 15.0_f32, 6.0_f32, 3.0_f32),
                };
            let style = find_style(styles, heading.style_id.as_deref());
            let font_size = style
                .and_then(|value| value.font_size_pt)
                .unwrap_or(default_font_size);
            let line_height = style
                .and_then(|value| value.font_size_pt)
                .map(|size| (size * 1.25).max(size + 2.0))
                .unwrap_or(default_line_height);
            let bold = style.and_then(|value| value.bold).unwrap_or(true);
            let italic = style.and_then(|value| value.italic).unwrap_or(false);
            let font_family = style
                .and_then(|value| value.font_family.as_deref())
                .unwrap_or(DEFAULT_FAMILY);
            Ok(BlockSummary::Text(formatted_text_summary(
                &heading.text,
                &block.format,
                font_family,
                font_size,
                bold,
                italic,
                ParagraphSpacing {
                    line_height,
                    space_before,
                    space_after,
                },
                content_width,
                fonts,
                wrap_scratch,
            )?))
        }
        BlockContent::ListItem(item) => {
            let style = find_style(styles, item.style_id.as_deref());
            let font_size = style.and_then(|value| value.font_size_pt).unwrap_or(11.0);
            let bold = style.and_then(|value| value.bold).unwrap_or(false);
            let italic = style.and_then(|value| value.italic).unwrap_or(false);
            let font_family = style
                .and_then(|value| value.font_family.as_deref())
                .unwrap_or(DEFAULT_FAMILY);
            let face = fonts.resolve(font_family, bold, italic)?;
            let indent = (item.level as f32 + 1.0) * 18.0;
            let item_width = (content_width - indent).max(50.0);
            let count = crate::font::wrap_line_count_with_face(
                &item.text,
                font_size,
                item_width,
                item_width,
                &face,
                wrap_scratch,
            )?;
            if let Some(marker_text) = item.marker.as_deref() {
                let marker_family = item
                    .marker_format
                    .as_ref()
                    .and_then(|fmt| fmt.font_family.as_deref())
                    .unwrap_or(font_family);
                let marker_size = item
                    .marker_format
                    .as_ref()
                    .and_then(|fmt| fmt.font_size_pt)
                    .unwrap_or(font_size);
                let marker_bold = item
                    .marker_format
                    .as_ref()
                    .and_then(|fmt| fmt.bold)
                    .unwrap_or(bold);
                let marker_italic = item
                    .marker_format
                    .as_ref()
                    .and_then(|fmt| fmt.italic)
                    .unwrap_or(italic);
                let _ = fonts
                    .resolve(marker_family, marker_bold, marker_italic)?
                    .shape_cached(marker_text, marker_size)?;
            }
            let default_line_height = (font_size * 1.27).max(font_size + 2.0);
            let line_height = resolved_line_height(&block.format, default_line_height);
            Ok(BlockSummary::Text(TextSummary {
                space_before: block.format.space_before_pt.unwrap_or(0.0).max(0.0),
                space_after: block.format.space_after_pt.unwrap_or(3.0).max(0.0),
                line_heights: LineHeights::Uniform {
                    count,
                    height: line_height,
                },
            }))
        }
        BlockContent::Note(note) => {
            let prefix = match note.kind {
                NoteKind::Footnote => format!("[Footnote {}] ", note.note_id),
                NoteKind::Endnote => format!("[Endnote {}] ", note.note_id),
            };
            let font_size = 9.0_f32;
            let displayed = format!("{prefix}{}", note.text);
            let face = fonts.resolve(DEFAULT_FAMILY, false, false)?;
            let count = crate::font::wrap_line_count_with_face(
                &displayed,
                font_size,
                content_width,
                content_width,
                &face,
                wrap_scratch,
            )?;
            Ok(BlockSummary::Text(TextSummary {
                space_before: 0.0,
                space_after: 3.0,
                line_heights: LineHeights::Uniform {
                    count,
                    height: 12.0,
                },
            }))
        }
        BlockContent::Table(_) => Ok(BlockSummary::Table(crate::tables::measure_summary(
            block, geometry, styles, resources, fonts, font_table,
        )?)),
        BlockContent::Figure(figure) => {
            if figure.floating.is_some() {
                let _ = figure_dimensions(figure)?;
                Ok(BlockSummary::Atomic { height: 0.0 })
            } else {
                Ok(BlockSummary::Atomic {
                    height: figure_dimensions(figure)?.1 + 12.0,
                })
            }
        }
        BlockContent::Shape(shape) => Ok(BlockSummary::Atomic {
            height: shape_atomic_height(shape)?,
        }),
        BlockContent::Unknown(_) => Ok(BlockSummary::Atomic { height: 24.0 }),
    }
}

#[allow(clippy::too_many_arguments)]
fn formatted_text_summary(
    text: &str,
    format: &ParagraphFormat,
    font_family: &str,
    font_size: f32,
    bold: bool,
    italic: bool,
    defaults: ParagraphSpacing,
    content_width: f32,
    fonts: &FontBook,
    wrap_scratch: &mut crate::font::WrapScratch,
) -> Result<TextSummary, DocsightError> {
    let line_height = resolved_line_height(format, defaults.line_height);
    let indent_left = format.indent_left_pt.unwrap_or(0.0).max(0.0);
    let indent_right = format.indent_right_pt.unwrap_or(0.0).max(0.0);
    let indent_first_line = format.indent_first_line_pt.unwrap_or(0.0);
    let text_area = (content_width - indent_left - indent_right).max(1.0);
    let first_line_area = (text_area - indent_first_line.max(0.0)).max(1.0);
    let face = fonts.resolve(font_family, bold, italic)?;
    let count = crate::font::wrap_line_count_with_face(
        text,
        font_size,
        first_line_area,
        text_area,
        &face,
        wrap_scratch,
    )?;
    Ok(TextSummary {
        space_before: format
            .space_before_pt
            .unwrap_or(defaults.space_before)
            .max(0.0),
        space_after: format
            .space_after_pt
            .unwrap_or(defaults.space_after)
            .max(0.0),
        line_heights: LineHeights::Uniform {
            count,
            height: line_height,
        },
    })
}

fn text_summary_from_metrics(metrics: &TextMetrics) -> TextSummary {
    let line_heights = match metrics.lines.first() {
        Some(first)
            if metrics
                .lines
                .iter()
                .all(|line| line.height.to_bits() == first.height.to_bits()) =>
        {
            LineHeights::Uniform {
                count: metrics.lines.len(),
                height: first.height,
            }
        }
        Some(_) => LineHeights::PerLine(metrics.lines.iter().map(|line| line.height).collect()),
        None => LineHeights::Uniform {
            count: 0,
            height: metrics.line_height,
        },
    };
    TextSummary {
        space_before: metrics.space_before,
        space_after: metrics.space_after,
        line_heights,
    }
}

impl TextMetrics {
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    pub fn collect_run_vertical_spans(&self, base_y: f32, out: &mut Vec<(f32, f32)>) {
        if self.marker.is_some() {
            let y = base_y + self.space_before;
            out.push((y, y + self.line_height));
        }
        let mut y = base_y + self.space_before;
        for line in &self.lines {
            if !line.text.is_empty() {
                out.push((y, y + line.height));
            }
            y += line.height;
        }
    }

    pub fn fragment_height(&self, lines: &Range<usize>) -> f32 {
        let before = if lines.start == 0 {
            self.space_before
        } else {
            0.0
        };
        let after = if lines.end == self.lines.len() {
            self.space_after
        } else {
            0.0
        };
        (before
            + self.lines[lines.clone()]
                .iter()
                .map(|line| line.height)
                .sum::<f32>()
            + after)
            .max(1.0)
    }

    pub fn full_height(&self) -> f32 {
        self.fragment_height(&(0..self.lines.len()))
    }

    pub fn lines_fitting(&self, start: usize, available: f32) -> usize {
        let mut height = 0.0;
        self.lines[start..]
            .iter()
            .take_while(|line| {
                height += line.height;
                height <= available + 0.001
            })
            .count()
    }

    pub fn emit(
        &self,
        lines: &Range<usize>,
        top: f32,
        fonts: &FontBook,
        font_table: &[FontDeclaration],
    ) -> Result<Vec<TextRunLayout>, DocsightError> {
        let before = if lines.start == 0 {
            self.space_before
        } else {
            0.0
        };
        let mut runs = Vec::with_capacity(lines.len() + 1);
        if lines.start == 0
            && let Some(marker) = &self.marker
        {
            let family = marker
                .format
                .font_family
                .as_deref()
                .unwrap_or(&self.font_family);
            let size = marker.format.font_size_pt.unwrap_or(self.font_size);
            let bold = marker.format.bold.unwrap_or(self.bold);
            let italic = marker.format.italic.unwrap_or(self.italic);
            runs.push(TextRunLayout {
                text: marker.text.clone(),
                font_size: size,
                bold,
                italic,
                font_family: family.to_owned(),
                bbox: Rect::new(
                    marker.x,
                    top + before,
                    marker.x + marker.width,
                    top + before + self.line_height,
                )?,
                color_argb: self.color_argb,
                baseline: top + before + fonts.resolve(family, bold, italic)?.ascent(size)?,
                underline: None,
                strike: None,
                highlight_argb: None,
                rtl: false,
            });
        }
        let mut y = top + before;
        let total_lines = self.lines.len();
        for (line_offset, line) in self.lines[lines.clone()].iter().enumerate() {
            let line_index = lines.start + line_offset;
            if line.text.is_empty() {
                y += line.height;
                continue;
            }
            let apply_justify =
                line.justify && !line.ends_with_hard_break && line_index + 1 < total_lines;
            if !line.runs.is_empty() {
                let emitted = emit_rich_line(self, line, y, apply_justify, fonts, font_table)?;
                runs.extend(emitted);
                y += line.height;
                continue;
            }
            let emitted = emit_plain_line(self, line, y, apply_justify, fonts)?;
            runs.extend(emitted);
            y += line.height;
        }
        Ok(runs)
    }
}

fn transform_text_pieces_mapped(
    text: &str,
    size: f32,
    caps: Option<bool>,
    small_caps: Option<bool>,
) -> Vec<(String, f32, Vec<usize>)> {
    if caps == Some(true) {
        let mut out = String::new();
        let mut char_to_orig = Vec::new();
        for (orig_idx, ch) in text.chars().enumerate() {
            for upper in ch.to_uppercase() {
                out.push(upper);
                char_to_orig.push(orig_idx);
            }
        }
        return vec![(out, size, char_to_orig)];
    }
    if small_caps == Some(true) {
        let mut pieces: Vec<(String, f32, Vec<usize>)> = Vec::new();
        let mut buf = String::new();
        let mut orig_map = Vec::new();
        let mut current_size = size;
        for (orig_idx, ch) in text.chars().enumerate() {
            let (piece_str, piece_size) = if ch.is_lowercase() {
                (ch.to_uppercase().to_string(), (size * 0.8).max(1.0))
            } else {
                (ch.to_string(), size)
            };
            if !buf.is_empty() && (piece_size - current_size).abs() > 0.001 {
                pieces.push((
                    std::mem::take(&mut buf),
                    current_size,
                    std::mem::take(&mut orig_map),
                ));
            }
            current_size = piece_size;
            for mapped in piece_str.chars() {
                buf.push(mapped);
                orig_map.push(orig_idx);
            }
        }
        if !buf.is_empty() {
            pieces.push((buf, current_size, orig_map));
        }
        return pieces;
    }
    let orig_map: Vec<usize> = (0..text.chars().count()).collect();
    vec![(text.to_owned(), size, orig_map)]
}

fn transform_text_pieces(
    text: &str,
    size: f32,
    caps: Option<bool>,
    small_caps: Option<bool>,
) -> Vec<(String, f32)> {
    transform_text_pieces_mapped(text, size, caps, small_caps)
        .into_iter()
        .map(|(piece, sz, _)| (piece, sz))
        .collect()
}

struct RichLineChunk<'a> {
    run: &'a InlineRun,
    text: String,
    rtl: bool,
    char_start: usize,
}

fn compute_rich_line_chunks<'a>(
    visible_runs: &[&'a InlineRun],
    base_rtl: bool,
    bidi_scratch: &mut crate::bidi::BidiScratch,
    bidi_runs: &mut Vec<crate::bidi::BidiRun>,
) -> Vec<RichLineChunk<'a>> {
    let mut flat_chars: Vec<(char, &'a InlineRun)> = Vec::new();
    let mut full_text = String::new();
    for run in visible_runs {
        for ch in run.text.chars() {
            flat_chars.push((ch, *run));
            full_text.push(ch);
        }
    }
    if crate::bidi::line_has_rtl(&full_text) {
        crate::bidi::resolve_bidi_runs_into(&full_text, base_rtl, bidi_scratch, bidi_runs);
        let mut out = Vec::new();
        for bidi_run in bidi_runs.iter() {
            let mut idx = bidi_run.char_start;
            while idx < bidi_run.char_end {
                let owner = flat_chars[idx].1;
                let seg_start = idx;
                let mut seg = String::new();
                while idx < bidi_run.char_end && std::ptr::eq(flat_chars[idx].1, owner) {
                    seg.push(flat_chars[idx].0);
                    idx += 1;
                }
                out.push(RichLineChunk {
                    run: owner,
                    text: seg,
                    rtl: bidi_run.rtl,
                    char_start: seg_start,
                });
            }
        }
        out
    } else {
        let mut cursor = 0_usize;
        visible_runs
            .iter()
            .map(|run| {
                let char_start = cursor;
                cursor += run.text.chars().count();
                RichLineChunk {
                    run,
                    text: run.text.clone(),
                    rtl: false,
                    char_start,
                }
            })
            .collect()
    }
}

#[allow(clippy::too_many_arguments)]
fn effective_run_props<'a>(
    run: &'a InlineRun,
    text: &str,
    default_family: &'a str,
    default_size: f32,
    default_bold: bool,
    default_italic: bool,
    book: &FontBook,
    font_table: &'a [FontDeclaration],
) -> (&'a str, f32, bool, bool) {
    let has_cs = text
        .chars()
        .any(|ch| crate::bidi::is_rtl_char(ch) || crate::bidi::is_indic_char(ch));
    let size = if has_cs {
        run.format
            .font_size_cs_pt
            .or(run.format.font_size_pt)
            .unwrap_or(default_size)
    } else {
        run.format.font_size_pt.unwrap_or(default_size)
    };
    let bold = if has_cs {
        run.format
            .bold_cs
            .or(run.format.bold)
            .unwrap_or(default_bold)
    } else {
        run.format.bold.unwrap_or(default_bold)
    };
    let italic = if has_cs {
        run.format
            .italic_cs
            .or(run.format.italic)
            .unwrap_or(default_italic)
    } else {
        run.format.italic.unwrap_or(default_italic)
    };
    let base = run.format.font_family.as_deref().unwrap_or(default_family);
    let (resolved_base, _) =
        crate::bidi::resolve_font_with_alt(base, font_table, bold, italic, book);
    let resolved_ea = run
        .format
        .font_family_ea
        .as_deref()
        .map(|name| crate::bidi::resolve_font_with_alt(name, font_table, bold, italic, book).0);
    let resolved_cs = run
        .format
        .font_family_cs
        .as_deref()
        .map(|name| crate::bidi::resolve_font_with_alt(name, font_table, bold, italic, book).0);
    let family = crate::bidi::select_script_font(
        text,
        resolved_base,
        resolved_ea,
        resolved_cs,
        bold,
        italic,
        book,
    );
    (family, size, bold, italic)
}

fn next_tab_position(
    relative_x: f32,
    tab_stops: &[TabStop],
    seg_width: f32,
    seg_text: &str,
) -> f32 {
    let mut stops: Vec<&TabStop> = tab_stops
        .iter()
        .filter(|stop| stop.alignment != TabAlignment::Clear && stop.position_pt.is_finite())
        .collect();
    stops.sort_by(|a, b| a.position_pt.total_cmp(&b.position_pt));
    if let Some(stop) = stops
        .into_iter()
        .find(|stop| stop.position_pt > relative_x + 0.01)
    {
        return match stop.alignment {
            TabAlignment::Left | TabAlignment::Clear => stop.position_pt,
            TabAlignment::Center => (stop.position_pt - seg_width / 2.0).max(relative_x),
            TabAlignment::Right => (stop.position_pt - seg_width).max(relative_x),
            TabAlignment::Decimal => {
                let prefix_w = if let Some((whole, _)) = seg_text.split_once('.') {
                    let total_chars = seg_text.chars().count().max(1) as f32;
                    seg_width * (whole.chars().count() as f32 / total_chars)
                } else {
                    seg_width
                };
                (stop.position_pt - prefix_w).max(relative_x)
            }
        };
    }
    ((relative_x / 36.0).floor() + 1.0) * 36.0
}

#[allow(clippy::too_many_arguments)]
fn build_text_run_layout(
    text: String,
    family: &str,
    size: f32,
    bold: bool,
    italic: bool,
    color_argb: u32,
    x: f32,
    y: f32,
    height: f32,
    width: f32,
    ascent: f32,
    underline: bool,
    strike: bool,
    highlight_argb: Option<u32>,
    rtl: bool,
    face: &docsight_fonts::FontFace,
) -> Result<TextRunLayout, DocsightError> {
    let w = width.max(0.01);
    let underline_rect = if underline {
        let (offset, thickness) = face.underline_metrics(size)?;
        Some(Rect::new(
            x,
            y + ascent + offset,
            x + w,
            y + ascent + offset + thickness,
        )?)
    } else {
        None
    };
    let strike_rect = if strike {
        let sy = y + ascent * 0.65;
        let thick = (size * 0.06).max(0.5);
        Some(Rect::new(x, sy, x + w, sy + thick)?)
    } else {
        None
    };
    Ok(TextRunLayout {
        text,
        font_size: size,
        bold,
        italic,
        font_family: family.to_owned(),
        bbox: Rect::new(x, y, x + w, y + height)?,
        color_argb,
        baseline: y + ascent,
        underline: underline_rect,
        strike: strike_rect,
        highlight_argb,
        rtl,
    })
}

fn emit_rich_line(
    metrics: &TextMetrics,
    line: &TextLine,
    y: f32,
    apply_justify: bool,
    book: &FontBook,
    font_table: &[FontDeclaration],
) -> Result<Vec<TextRunLayout>, DocsightError> {
    let visible_runs: Vec<&InlineRun> = line
        .runs
        .iter()
        .filter(|run| run.format.vanish != Some(true) && !run.text.is_empty())
        .collect();
    if visible_runs.is_empty() {
        return Ok(Vec::new());
    }
    let mut bidi_scratch = crate::bidi::BidiScratch::default();
    let mut bidi_runs = Vec::new();
    let ordered_chunks = compute_rich_line_chunks(
        &visible_runs,
        line.base_rtl,
        &mut bidi_scratch,
        &mut bidi_runs,
    );
    let ascent = ordered_chunks.iter().try_fold(0.0_f32, |ascent, chunk| {
        let (family, size, bold, italic) = effective_run_props(
            chunk.run,
            &chunk.text,
            &metrics.font_family,
            metrics.font_size,
            metrics.bold,
            metrics.italic,
            book,
            font_table,
        );
        Ok::<_, DocsightError>(ascent.max(book.resolve(family, bold, italic)?.ascent(size)?))
    })?;

    if apply_justify {
        struct JustifySegment<'a> {
            run: &'a InlineRun,
            text: String,
            family: &'a str,
            size: f32,
            bold: bool,
            italic: bool,
            is_space: bool,
            rtl: bool,
        }
        let mut segments: Vec<JustifySegment<'_>> = Vec::new();
        let mut natural_width = 0.0_f32;
        let mut space_gaps = 0_usize;
        for chunk in ordered_chunks {
            let (family, base_size, bold, italic) = effective_run_props(
                chunk.run,
                &chunk.text,
                &metrics.font_family,
                metrics.font_size,
                metrics.bold,
                metrics.italic,
                book,
                font_table,
            );
            let face = book.resolve(family, bold, italic)?;
            for (piece, size) in transform_text_pieces(
                &chunk.text,
                base_size,
                chunk.run.format.caps,
                chunk.run.format.small_caps,
            ) {
                let chars: Vec<char> = piece.chars().collect();
                let mut idx = 0_usize;
                while idx < chars.len() {
                    if chars[idx] == ' ' {
                        let w = face
                            .shape_cached_with_direction(" ", size, chunk.rtl)?
                            .width;
                        natural_width += w;
                        segments.push(JustifySegment {
                            run: chunk.run,
                            text: " ".to_owned(),
                            family,
                            size,
                            bold,
                            italic,
                            is_space: true,
                            rtl: chunk.rtl,
                        });
                        idx += 1;
                    } else {
                        let start = idx;
                        while idx < chars.len() && chars[idx] != ' ' {
                            idx += 1;
                        }
                        let word: String = chars[start..idx].iter().collect();
                        let w = face
                            .shape_cached_with_direction(&word, size, chunk.rtl)?
                            .width;
                        natural_width += w;
                        segments.push(JustifySegment {
                            run: chunk.run,
                            text: word,
                            family,
                            size,
                            bold,
                            italic,
                            is_space: false,
                            rtl: chunk.rtl,
                        });
                    }
                }
            }
        }
        while segments.last().is_some_and(|seg| seg.is_space) {
            if let Some(seg) = segments.pop() {
                natural_width -= book
                    .resolve(seg.family, seg.bold, seg.italic)?
                    .shape_cached_with_direction(&seg.text, seg.size, seg.rtl)?
                    .width;
            }
        }
        for seg in &segments {
            if seg.is_space {
                space_gaps += 1;
            }
        }
        let extra = if space_gaps > 0 && line.line_limit > natural_width + 0.001 {
            (line.line_limit - natural_width) / space_gaps as f32
        } else {
            0.0
        };
        let mut x = line.x;
        let mut runs = Vec::new();
        for seg in segments {
            let face = book.resolve(seg.family, seg.bold, seg.italic)?;
            let width = face
                .shape_cached_with_direction(&seg.text, seg.size, seg.rtl)?
                .width;
            if seg.is_space {
                x += width + extra;
            } else {
                runs.push(build_text_run_layout(
                    seg.text,
                    seg.family,
                    seg.size,
                    seg.bold,
                    seg.italic,
                    seg.run.format.color_argb.unwrap_or(metrics.color_argb),
                    x,
                    y,
                    line.height,
                    width,
                    ascent,
                    seg.run.format.underline == Some(true),
                    seg.run.format.strike == Some(true),
                    seg.run
                        .format
                        .highlight
                        .as_deref()
                        .and_then(crate::bidi::highlight_color_argb),
                    seg.rtl,
                    &face,
                )?);
                x += width;
            }
        }
        return Ok(runs);
    }

    let mut x = line.x;
    let mut runs = Vec::new();
    for chunk in ordered_chunks {
        let (run, seg_text, rtl) = (chunk.run, chunk.text, chunk.rtl);
        let (family, base_size, bold, italic) = effective_run_props(
            run,
            &seg_text,
            &metrics.font_family,
            metrics.font_size,
            metrics.bold,
            metrics.italic,
            book,
            font_table,
        );
        let face = book.resolve(family, bold, italic)?;
        let highlight = run
            .format
            .highlight
            .as_deref()
            .and_then(crate::bidi::highlight_color_argb);
        for (piece, size) in
            transform_text_pieces(&seg_text, base_size, run.format.caps, run.format.small_caps)
        {
            if !rtl && piece.contains('\t') {
                let mut parts = piece.split('\t').peekable();
                while let Some(part) = parts.next() {
                    if !part.is_empty() {
                        let width = face.shape_cached(part, size)?.width;
                        runs.push(build_text_run_layout(
                            part.to_owned(),
                            family,
                            size,
                            bold,
                            italic,
                            run.format.color_argb.unwrap_or(metrics.color_argb),
                            x,
                            y,
                            line.height,
                            width,
                            ascent,
                            run.format.underline == Some(true),
                            run.format.strike == Some(true),
                            highlight,
                            false,
                            &face,
                        )?);
                        x += width;
                    }
                    if parts.peek().is_some() {
                        let next_text = parts.peek().copied().unwrap_or("");
                        let next_w = if next_text.is_empty() {
                            0.0
                        } else {
                            face.shape_cached(next_text, size)?.width
                        };
                        let rel_x = (x - line.line_origin_x).max(0.0);
                        let target_rel =
                            next_tab_position(rel_x, &line.tab_stops, next_w, next_text);
                        x = line.line_origin_x + target_rel.max(rel_x);
                    }
                }
                continue;
            }
            let width = face.shape_cached_with_direction(&piece, size, rtl)?.width;
            runs.push(build_text_run_layout(
                piece,
                family,
                size,
                bold,
                italic,
                run.format.color_argb.unwrap_or(metrics.color_argb),
                x,
                y,
                line.height,
                width,
                ascent,
                run.format.underline == Some(true),
                run.format.strike == Some(true),
                highlight,
                rtl,
                &face,
            )?);
            x += width;
        }
    }
    Ok(runs)
}

fn emit_plain_line(
    metrics: &TextMetrics,
    line: &TextLine,
    y: f32,
    apply_justify: bool,
    fonts: &FontBook,
) -> Result<Vec<TextRunLayout>, DocsightError> {
    let face = fonts.resolve(&metrics.font_family, metrics.bold, metrics.italic)?;
    let ascent = face.ascent(metrics.font_size)?;
    let has_rtl = crate::bidi::line_has_rtl(&line.text);
    let mut runs = Vec::new();
    if has_rtl {
        let chars: Vec<char> = line.text.chars().collect();
        let mut bidi_scratch = crate::bidi::BidiScratch::default();
        let mut bidi_runs = Vec::new();
        crate::bidi::resolve_bidi_runs_into(
            &line.text,
            line.base_rtl,
            &mut bidi_scratch,
            &mut bidi_runs,
        );
        if apply_justify {
            let mut segments: Vec<(String, bool, bool)> = Vec::new();
            let mut natural_width = 0.0_f32;
            let mut space_gaps = 0_usize;
            for bidi_run in bidi_runs {
                let seg_chars = &chars[bidi_run.char_start..bidi_run.char_end];
                let mut idx = 0_usize;
                while idx < seg_chars.len() {
                    if seg_chars[idx] == ' ' {
                        natural_width += face
                            .shape_cached_with_direction(" ", metrics.font_size, bidi_run.rtl)?
                            .width;
                        segments.push((" ".to_owned(), true, bidi_run.rtl));
                        idx += 1;
                    } else {
                        let start = idx;
                        while idx < seg_chars.len() && seg_chars[idx] != ' ' {
                            idx += 1;
                        }
                        let word: String = seg_chars[start..idx].iter().collect();
                        natural_width += face
                            .shape_cached_with_direction(&word, metrics.font_size, bidi_run.rtl)?
                            .width;
                        segments.push((word, false, bidi_run.rtl));
                    }
                }
            }
            while segments.last().is_some_and(|(_, is_space, _)| *is_space) {
                if let Some((text, _, rtl)) = segments.pop() {
                    natural_width -= face
                        .shape_cached_with_direction(&text, metrics.font_size, rtl)?
                        .width;
                }
            }
            for (_, is_space, _) in &segments {
                if *is_space {
                    space_gaps += 1;
                }
            }
            let extra = if space_gaps > 0 && line.line_limit > natural_width + 0.001 {
                (line.line_limit - natural_width) / space_gaps as f32
            } else {
                0.0
            };
            let mut x = line.x;
            for (text, is_space, rtl) in segments {
                let w = face
                    .shape_cached_with_direction(&text, metrics.font_size, rtl)?
                    .width;
                if is_space {
                    x += w + extra;
                } else {
                    runs.push(build_text_run_layout(
                        text,
                        &metrics.font_family,
                        metrics.font_size,
                        metrics.bold,
                        metrics.italic,
                        metrics.color_argb,
                        x,
                        y,
                        line.height,
                        w,
                        ascent,
                        false,
                        false,
                        None,
                        rtl,
                        &face,
                    )?);
                    x += w;
                }
            }
            return Ok(runs);
        }
        let mut x = line.x;
        for bidi_run in bidi_runs {
            let seg: String = chars[bidi_run.char_start..bidi_run.char_end]
                .iter()
                .collect();
            let width = face
                .shape_cached_with_direction(&seg, metrics.font_size, bidi_run.rtl)?
                .width;
            runs.push(build_text_run_layout(
                seg,
                &metrics.font_family,
                metrics.font_size,
                metrics.bold,
                metrics.italic,
                metrics.color_argb,
                x,
                y,
                line.height,
                width,
                ascent,
                false,
                false,
                None,
                bidi_run.rtl,
                &face,
            )?);
            x += width;
        }
        return Ok(runs);
    }
    if apply_justify {
        let trimmed = line.text.trim_end_matches(' ');
        let words: Vec<&str> = trimmed.split(' ').collect();
        let gaps = words.len().saturating_sub(1);
        if gaps > 0 {
            let space_w = face.shape_cached(" ", metrics.font_size)?.width;
            let mut word_widths = Vec::with_capacity(words.len());
            let mut natural_width = space_w * gaps as f32;
            for word in &words {
                let w = face.shape_cached(word, metrics.font_size)?.width;
                natural_width += w;
                word_widths.push(w);
            }
            let extra = if line.line_limit > natural_width + 0.001 {
                (line.line_limit - natural_width) / gaps as f32
            } else {
                0.0
            };
            let mut x = line.x;
            for (word, w) in words.into_iter().zip(word_widths) {
                if !word.is_empty() {
                    runs.push(build_text_run_layout(
                        word.to_owned(),
                        &metrics.font_family,
                        metrics.font_size,
                        metrics.bold,
                        metrics.italic,
                        metrics.color_argb,
                        x,
                        y,
                        line.height,
                        w,
                        ascent,
                        false,
                        false,
                        None,
                        false,
                        &face,
                    )?);
                }
                x += w + space_w + extra;
            }
            return Ok(runs);
        }
    }
    if line.text.contains('\t') {
        let mut x = line.x;
        let mut parts = line.text.split('\t').peekable();
        while let Some(part) = parts.next() {
            if !part.is_empty() {
                let w = face.shape_cached(part, metrics.font_size)?.width;
                runs.push(build_text_run_layout(
                    part.to_owned(),
                    &metrics.font_family,
                    metrics.font_size,
                    metrics.bold,
                    metrics.italic,
                    metrics.color_argb,
                    x,
                    y,
                    line.height,
                    w,
                    ascent,
                    false,
                    false,
                    None,
                    false,
                    &face,
                )?);
                x += w;
            }
            if parts.peek().is_some() {
                let next_text = parts.peek().copied().unwrap_or("");
                let next_w = if next_text.is_empty() {
                    0.0
                } else {
                    face.shape_cached(next_text, metrics.font_size)?.width
                };
                let rel_x = (x - line.line_origin_x).max(0.0);
                let target_rel = next_tab_position(rel_x, &line.tab_stops, next_w, next_text);
                x = line.line_origin_x + target_rel.max(rel_x);
            }
        }
        return Ok(runs);
    }
    runs.push(build_text_run_layout(
        line.text.clone(),
        &metrics.font_family,
        metrics.font_size,
        metrics.bold,
        metrics.italic,
        metrics.color_argb,
        line.x,
        y,
        line.height,
        line.width,
        ascent,
        false,
        false,
        None,
        false,
        &face,
    )?);
    Ok(runs)
}

#[derive(Clone, Debug)]
pub(crate) enum Measured {
    Text(Box<TextMetrics>),
    Table(Box<crate::tables::TableMetrics>),
    Atomic { height: f32 },
}

#[derive(Clone, Debug)]
pub(crate) struct EmittedBlock {
    pub height: f32,
    pub runs: Vec<TextRunLayout>,
    pub borders: Vec<BorderLayout>,
    pub images: Vec<ImageLayout>,
    pub fills: Vec<crate::layout::FillLayout>,
    pub shapes: Vec<ShapeLayout>,
    pub projected_shape_blocks: Option<Vec<Block>>,
    pub warnings: Vec<Diagnostic>,
}

pub(crate) fn measure_block(
    block: &Block,
    geometry: &SectionGeometry,
    styles: &[Style],
    resources: &[Resource],
    fonts: &FontBook,
    font_table: &[FontDeclaration],
) -> Result<Measured, DocsightError> {
    let content_width = geometry.content_width();
    let margin_left = geometry.margin_left;
    if !block.inline_runs.is_empty() {
        return Ok(Measured::Text(Box::new(rich_text(
            block, geometry, styles, fonts, font_table,
        )?)));
    }
    match &block.content {
        BlockContent::Paragraph(paragraph) => {
            let style = find_style(styles, paragraph.style_id.as_deref());
            let font_size = style.and_then(|value| value.font_size_pt).unwrap_or(11.0);
            let spacing = ParagraphSpacing {
                line_height: (font_size * 1.27).max(font_size + 2.0),
                space_before: 0.0,
                space_after: 4.0,
            };
            Ok(Measured::Text(Box::new(formatted_text(
                &paragraph.text,
                &block.format,
                TextStyle {
                    font_size,
                    bold: style.and_then(|value| value.bold).unwrap_or(false),
                    italic: style.and_then(|value| value.italic).unwrap_or(false),
                    font_family: style
                        .and_then(|value| value.font_family.clone())
                        .unwrap_or_else(|| DEFAULT_FAMILY.to_owned()),
                    color_argb: BODY_COLOR,
                },
                spacing,
                margin_left,
                content_width,
                fonts,
            )?)))
        }
        BlockContent::Heading(heading) => {
            let (default_font_size, default_line_height, space_before, space_after) =
                match heading.level {
                    1 => (16.0_f32, 20.0_f32, 10.0_f32, 5.0_f32),
                    2 => (13.0_f32, 17.0_f32, 8.0_f32, 4.0_f32),
                    _ => (12.0_f32, 15.0_f32, 6.0_f32, 3.0_f32),
                };
            let style = find_style(styles, heading.style_id.as_deref());
            let font_size = style
                .and_then(|value| value.font_size_pt)
                .unwrap_or(default_font_size);
            let line_height = style
                .and_then(|value| value.font_size_pt)
                .map(|size| (size * 1.25).max(size + 2.0))
                .unwrap_or(default_line_height);
            Ok(Measured::Text(Box::new(formatted_text(
                &heading.text,
                &block.format,
                TextStyle {
                    font_size,
                    bold: style.and_then(|value| value.bold).unwrap_or(true),
                    italic: style.and_then(|value| value.italic).unwrap_or(false),
                    font_family: style
                        .and_then(|value| value.font_family.clone())
                        .unwrap_or_else(|| DEFAULT_FAMILY.to_owned()),
                    color_argb: BODY_COLOR,
                },
                ParagraphSpacing {
                    line_height,
                    space_before,
                    space_after,
                },
                margin_left,
                content_width,
                fonts,
            )?)))
        }
        BlockContent::ListItem(item) => {
            let style = find_style(styles, item.style_id.as_deref());
            let font_size = style.and_then(|value| value.font_size_pt).unwrap_or(11.0);
            let bold = style.and_then(|value| value.bold).unwrap_or(false);
            let italic = style.and_then(|value| value.italic).unwrap_or(false);
            let font_family = style
                .and_then(|value| value.font_family.clone())
                .unwrap_or_else(|| DEFAULT_FAMILY.to_owned());
            let face = fonts.resolve(&font_family, bold, italic)?;
            let indent = (item.level as f32 + 1.0) * 18.0;
            let item_width = (content_width - indent).max(50.0);
            let wrapped =
                crate::font::wrap_with_face(&item.text, font_size, item_width, item_width, &face)?;
            let marker = item
                .marker
                .as_deref()
                .map(|marker_text| {
                    let marker_format = item.marker_format.clone().unwrap_or_default();
                    let marker_family =
                        marker_format.font_family.as_deref().unwrap_or(&font_family);
                    let marker_size = marker_format.font_size_pt.unwrap_or(font_size);
                    let marker_bold = marker_format.bold.unwrap_or(bold);
                    let marker_italic = marker_format.italic.unwrap_or(italic);
                    Ok::<_, DocsightError>(Marker {
                        text: marker_text.to_owned(),
                        x: margin_left + indent - 14.0,
                        width: fonts
                            .resolve(marker_family, marker_bold, marker_italic)?
                            .shape_cached(marker_text, marker_size)?
                            .width,
                        format: marker_format,
                    })
                })
                .transpose()?;
            let default_line_height = (font_size * 1.27).max(font_size + 2.0);
            let line_height = resolved_line_height(&block.format, default_line_height);
            let mut lines =
                positioned_lines(wrapped, font_size, 0, |_, _| margin_left + indent, &face)?;
            for line in &mut lines {
                line.height = line_height;
            }
            Ok(Measured::Text(Box::new(TextMetrics {
                font_size,
                bold,
                italic,
                font_family,
                color_argb: BODY_COLOR,
                line_height,
                space_before: block.format.space_before_pt.unwrap_or(0.0).max(0.0),
                space_after: block.format.space_after_pt.unwrap_or(3.0).max(0.0),
                lines,
                marker,
            })))
        }
        BlockContent::Note(note) => {
            let prefix = match note.kind {
                NoteKind::Footnote => format!("[Footnote {}] ", note.note_id),
                NoteKind::Endnote => format!("[Endnote {}] ", note.note_id),
            };
            let font_size = 9.0_f32;
            let displayed = format!("{prefix}{}", note.text);
            let face = fonts.resolve(DEFAULT_FAMILY, false, false)?;
            let wrapped = crate::font::wrap_with_face(
                &displayed,
                font_size,
                content_width,
                content_width,
                &face,
            )?;
            let mut lines = positioned_lines(
                wrapped,
                font_size,
                prefix.chars().count(),
                |_, _| margin_left,
                &face,
            )?;
            for line in &mut lines {
                line.height = 12.0;
            }
            Ok(Measured::Text(Box::new(TextMetrics {
                font_size,
                bold: false,
                italic: false,
                font_family: DEFAULT_FAMILY.to_owned(),
                color_argb: NOTE_COLOR,
                line_height: 12.0,
                space_before: 0.0,
                space_after: 3.0,
                lines,
                marker: None,
            })))
        }
        BlockContent::Table(_) => Ok(Measured::Table(Box::new(crate::tables::measure(
            block, geometry, styles, resources, fonts, font_table,
        )?))),
        BlockContent::Figure(figure) => {
            if figure.floating.is_some() {
                let _ = figure_dimensions(figure)?;
                Ok(Measured::Atomic { height: 0.0 })
            } else {
                Ok(Measured::Atomic {
                    height: figure_dimensions(figure)?.1 + 12.0,
                })
            }
        }
        BlockContent::Shape(shape) => Ok(Measured::Atomic {
            height: shape_atomic_height(shape)?,
        }),
        BlockContent::Unknown(_) => Ok(Measured::Atomic { height: 24.0 }),
    }
}

struct TextStyle {
    font_size: f32,
    bold: bool,
    italic: bool,
    font_family: String,
    color_argb: u32,
}

struct ParagraphSpacing {
    line_height: f32,
    space_before: f32,
    space_after: f32,
}

fn resolved_line_height(format: &ParagraphFormat, default_line_height: f32) -> f32 {
    match format.line_height_pt {
        Some(height) if format.exact_line_height => height,
        Some(height) => height.max(default_line_height),
        None => match format.line_spacing {
            Some(multiple) if multiple.is_finite() && multiple > 0.0 => {
                default_line_height * multiple
            }
            _ => default_line_height,
        },
    }
    .max(0.1)
}

fn block_base_style(block: &Block, styles: &[Style]) -> TextStyle {
    match &block.content {
        BlockContent::Paragraph(paragraph) => {
            let style = find_style(styles, paragraph.style_id.as_deref());
            TextStyle {
                font_size: style.and_then(|value| value.font_size_pt).unwrap_or(11.0),
                bold: style.and_then(|value| value.bold).unwrap_or(false),
                italic: style.and_then(|value| value.italic).unwrap_or(false),
                font_family: style
                    .and_then(|value| value.font_family.clone())
                    .unwrap_or_else(|| DEFAULT_FAMILY.to_owned()),
                color_argb: BODY_COLOR,
            }
        }
        BlockContent::Heading(heading) => {
            let default_font_size = match heading.level {
                1 => 16.0_f32,
                2 => 13.0_f32,
                _ => 12.0_f32,
            };
            let style = find_style(styles, heading.style_id.as_deref());
            TextStyle {
                font_size: style
                    .and_then(|value| value.font_size_pt)
                    .unwrap_or(default_font_size),
                bold: style.and_then(|value| value.bold).unwrap_or(true),
                italic: style.and_then(|value| value.italic).unwrap_or(false),
                font_family: style
                    .and_then(|value| value.font_family.clone())
                    .unwrap_or_else(|| DEFAULT_FAMILY.to_owned()),
                color_argb: BODY_COLOR,
            }
        }
        BlockContent::ListItem(item) => {
            let style = find_style(styles, item.style_id.as_deref());
            TextStyle {
                font_size: style.and_then(|value| value.font_size_pt).unwrap_or(11.0),
                bold: style.and_then(|value| value.bold).unwrap_or(false),
                italic: style.and_then(|value| value.italic).unwrap_or(false),
                font_family: style
                    .and_then(|value| value.font_family.clone())
                    .unwrap_or_else(|| DEFAULT_FAMILY.to_owned()),
                color_argb: BODY_COLOR,
            }
        }
        BlockContent::Note(_) => TextStyle {
            font_size: 9.0,
            bold: false,
            italic: false,
            font_family: DEFAULT_FAMILY.to_owned(),
            color_argb: NOTE_COLOR,
        },
        _ => TextStyle {
            font_size: 11.0,
            bold: false,
            italic: false,
            font_family: DEFAULT_FAMILY.to_owned(),
            color_argb: BODY_COLOR,
        },
    }
}

fn formatted_text(
    text: &str,
    format: &ParagraphFormat,
    style: TextStyle,
    defaults: ParagraphSpacing,
    margin_left: f32,
    content_width: f32,
    fonts: &FontBook,
) -> Result<TextMetrics, DocsightError> {
    let line_height = resolved_line_height(format, defaults.line_height);
    let indent_left = format.indent_left_pt.unwrap_or(0.0).max(0.0);
    let indent_right = format.indent_right_pt.unwrap_or(0.0).max(0.0);
    let indent_first_line = format.indent_first_line_pt.unwrap_or(0.0);
    let text_area = (content_width - indent_left - indent_right).max(1.0);
    let first_line_area = (text_area - indent_first_line.max(0.0)).max(1.0);
    let alignment = format.alignment.unwrap_or(TextAlignment::Left);
    let base_rtl = crate::bidi::paragraph_base_rtl(text);
    let justify = alignment == TextAlignment::Justify;
    let book = fonts;
    let face = book.resolve(&style.font_family, style.bold, style.italic)?;
    let wrapped =
        crate::font::wrap_with_face(text, style.font_size, first_line_area, text_area, &face)?;
    let mut lines = positioned_lines(
        wrapped,
        style.font_size,
        0,
        |index, width| {
            let first_line_offset = if index == 0 { indent_first_line } else { 0.0 };
            let left = margin_left + indent_left + first_line_offset.max(-indent_left);
            let available = (text_area - first_line_offset.max(0.0)).max(1.0);
            match alignment {
                TextAlignment::Left | TextAlignment::Justify => left,
                TextAlignment::Center => left + ((available - width) / 2.0).max(0.0),
                TextAlignment::Right => left + (available - width).max(0.0),
            }
        },
        &face,
    )?;
    for (index, line) in lines.iter_mut().enumerate() {
        line.height = line_height;
        line.justify = justify;
        line.line_limit = if index == 0 {
            first_line_area
        } else {
            text_area
        };
        line.base_rtl = base_rtl;
        line.tab_stops = format.tab_stops.clone();
        line.line_origin_x = margin_left + indent_left;
    }
    Ok(TextMetrics {
        font_size: style.font_size,
        bold: style.bold,
        italic: style.italic,
        font_family: style.font_family,
        color_argb: style.color_argb,
        line_height,
        space_before: format
            .space_before_pt
            .unwrap_or(defaults.space_before)
            .max(0.0),
        space_after: format
            .space_after_pt
            .unwrap_or(defaults.space_after)
            .max(0.0),
        lines,
        marker: None,
    })
}

fn positioned_lines(
    wrapped: Vec<WrappedLine>,
    font_size: f32,
    displayed_prefix_chars: usize,
    x_for: impl Fn(usize, f32) -> f32,
    face: &docsight_fonts::FontFace,
) -> Result<Vec<TextLine>, DocsightError> {
    wrapped
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            let width = face.shape_cached(&line.text, font_size)?.width.max(1.0);
            Ok(TextLine {
                x: x_for(index, width),
                width,
                start_char: line.start_char.saturating_sub(displayed_prefix_chars),
                text: line.text,
                runs: Vec::new(),
                height: font_size * 1.27,
                justify: false,
                line_limit: 0.0,
                ends_with_hard_break: false,
                base_rtl: false,
                tab_stops: Vec::new(),
                line_origin_x: 0.0,
            })
        })
        .collect()
}

fn rich_text(
    block: &Block,
    geometry: &SectionGeometry,
    styles: &[Style],
    fonts: &FontBook,
    font_table: &[FontDeclaration],
) -> Result<TextMetrics, DocsightError> {
    let text = block.text();
    if block
        .inline_runs
        .iter()
        .map(|run| run.text.as_str())
        .collect::<String>()
        != text
    {
        return Err(DocsightError::MalformedDocument {
            message: format!("inline runs disagree with the text of {}", block.id),
        });
    }
    let base_style = block_base_style(block, styles);
    let book = fonts;
    let characters: Vec<char> = text.chars().collect();
    let mut widths = vec![0.0_f32; characters.len()];
    let mut ranges = Vec::new();
    let mut start = 0_usize;
    let mut line_height = 0.0_f32;
    let mut largest_size = 0.0_f32;
    let base_rtl = crate::bidi::paragraph_base_rtl(&text);
    let mut bidi_scratch = crate::bidi::BidiScratch::default();
    let mut bidi_runs = Vec::new();
    for run in &block.inline_runs {
        let offsets: Vec<usize> = run.text.char_indices().map(|(offset, _)| offset).collect();
        let end = start + offsets.len();
        if run.format.vanish == Some(true) {
            ranges.push((start..end, run));
            start = end;
            continue;
        }
        for chunk in compute_rich_line_chunks(&[run], base_rtl, &mut bidi_scratch, &mut bidi_runs) {
            let seg_offset = start + chunk.char_start;
            let (family, size, bold, italic) = effective_run_props(
                run,
                &chunk.text,
                &base_style.font_family,
                base_style.font_size,
                base_style.bold,
                base_style.italic,
                book,
                font_table,
            );
            let face = book.resolve(family, bold, italic)?;
            for (piece, piece_size, orig_map) in transform_text_pieces_mapped(
                &chunk.text,
                size,
                run.format.caps,
                run.format.small_caps,
            ) {
                let shaped = face.shape_cached_with_direction(&piece, piece_size, chunk.rtl)?;
                line_height = line_height.max(shaped.ascent + shaped.descent + shaped.line_gap);
                largest_size = largest_size.max(piece_size);
                let piece_offsets: Vec<usize> =
                    piece.char_indices().map(|(offset, _)| offset).collect();
                for glyph in shaped.glyphs.iter() {
                    let piece_char_idx = piece_offsets
                        .partition_point(|offset| *offset <= glyph.cluster as usize)
                        .saturating_sub(1);
                    if let Some(&orig_idx) = orig_map.get(piece_char_idx)
                        && let Some(width) = widths.get_mut(seg_offset + orig_idx)
                    {
                        *width += glyph.advance;
                    }
                }
            }
        }
        ranges.push((start..end, run));
        start = end;
    }
    let format = &block.format;
    line_height = resolved_line_height(format, line_height);
    let list = match &block.content {
        BlockContent::ListItem(list) => Some(list),
        _ => None,
    };
    let left = format
        .indent_left_pt
        .unwrap_or_else(|| list.map_or(0.0, |list| 18.0 * (f32::from(list.level) + 1.0)));
    let right = format.indent_right_pt.unwrap_or(0.0);
    let first_indent = if list.is_some() {
        0.0
    } else {
        format.indent_first_line_pt.unwrap_or(0.0)
    };
    let available = geometry.content_width() - left - right;
    if available <= 0.0 {
        return Err(DocsightError::MalformedDocument {
            message: format!("paragraph {} indents leave no text area", block.id),
        });
    }
    let mut lines = Vec::new();
    let justify = format.alignment == Some(TextAlignment::Justify);
    let mut start = 0_usize;
    while start < characters.len() {
        let indent = if lines.is_empty() { first_indent } else { 0.0 };
        let limit = available - indent;
        let mut end = start;
        let mut width = 0.0;
        let mut last_break = None;
        while end < characters.len() && characters[end] != '\n' {
            if width + widths[end] > limit && end > start {
                break;
            }
            width += widths[end];
            end += 1;
            if end < characters.len()
                && characters[end] != '\n'
                && crate::bidi::can_break_after(characters[end - 1], characters[end])
            {
                last_break = Some(end);
            }
        }
        let ends_with_hard_break = end < characters.len() && characters[end] == '\n';
        if end < characters.len()
            && characters[end] != '\n'
            && let Some(boundary) = last_break
        {
            end = boundary;
        }
        let displayed: String = characters[start..end].iter().collect();
        let mut runs = Vec::new();
        let mut width = 0.0;
        let mut height = 0.0_f32;
        let mut saw_vanished = false;
        for (range, run) in &ranges {
            let a = start.max(range.start);
            let b = end.min(range.end);
            if a >= b {
                continue;
            }
            if run.format.vanish == Some(true) {
                saw_vanished = true;
                continue;
            }
            let mut fragment = (*run).clone();
            fragment.text = characters[a..b].iter().collect();
            runs.push(fragment);
        }
        let visible_refs: Vec<&InlineRun> = runs.iter().collect();
        for chunk in
            compute_rich_line_chunks(&visible_refs, base_rtl, &mut bidi_scratch, &mut bidi_runs)
        {
            let (family, base_size, bold, italic) = effective_run_props(
                chunk.run,
                &chunk.text,
                &base_style.font_family,
                base_style.font_size,
                base_style.bold,
                base_style.italic,
                book,
                font_table,
            );
            let face = book.resolve(family, bold, italic)?;
            for (piece, piece_size) in transform_text_pieces(
                &chunk.text,
                base_size,
                chunk.run.format.caps,
                chunk.run.format.small_caps,
            ) {
                let shaped = face.shape_cached_with_direction(&piece, piece_size, chunk.rtl)?;
                width += shaped.width;
                height = height.max(shaped.ascent + shaped.descent + shaped.line_gap);
            }
        }
        let x = geometry.margin_left
            + left
            + indent
            + match format.alignment.unwrap_or(TextAlignment::Left) {
                TextAlignment::Center => ((limit - width) / 2.0).max(0.0),
                TextAlignment::Right => (limit - width).max(0.0),
                _ => 0.0,
            };
        let displayed_text = if runs.is_empty() && saw_vanished {
            String::new()
        } else {
            displayed
        };
        lines.push(TextLine {
            text: displayed_text,
            x,
            width: width.max(0.01),
            start_char: start,
            runs,
            height: resolved_line_height(format, height),
            justify,
            line_limit: limit,
            ends_with_hard_break,
            base_rtl,
            tab_stops: format.tab_stops.clone(),
            line_origin_x: geometry.margin_left + left,
        });
        start = end;
        if start < characters.len() && characters[start] == '\n' {
            start += 1;
        }
    }
    if lines.is_empty() {
        lines.push(TextLine {
            text: String::new(),
            x: geometry.margin_left,
            width: 0.01,
            start_char: 0,
            runs: Vec::new(),
            height: line_height,
            justify: false,
            line_limit: available,
            ends_with_hard_break: false,
            base_rtl: false,
            tab_stops: Vec::new(),
            line_origin_x: geometry.margin_left + left,
        });
    }
    let marker = if let Some(list) = list {
        if let Some(text) = &list.marker {
            let mut marker_format = list.marker_format.clone().unwrap_or_default();
            let family = marker_format
                .font_family
                .as_deref()
                .or_else(|| {
                    block
                        .inline_runs
                        .first()
                        .and_then(|run| run.format.font_family.as_deref())
                })
                .unwrap_or(&base_style.font_family);
            let size = marker_format.font_size_pt.unwrap_or(largest_size);
            let family = family.to_owned();
            marker_format.font_family = Some(family.clone());
            marker_format.font_size_pt = Some(size);
            if let Some(first) = block.inline_runs.first() {
                marker_format.bold = marker_format.bold.or(first.format.bold);
                marker_format.italic = marker_format.italic.or(first.format.italic);
                marker_format.color_argb = marker_format.color_argb.or(first.format.color_argb);
            }
            marker_format.bold = marker_format.bold.or(Some(base_style.bold));
            marker_format.italic = marker_format.italic.or(Some(base_style.italic));
            let shaped = book
                .resolve(
                    &family,
                    marker_format.bold.unwrap_or(base_style.bold),
                    marker_format.italic.unwrap_or(base_style.italic),
                )?
                .shape_cached(text, size)?;
            Some(Marker {
                text: text.clone(),
                x: geometry.margin_left + left + format.indent_first_line_pt.unwrap_or(-18.0),
                width: shaped.width,
                format: marker_format,
            })
        } else {
            None
        }
    } else {
        None
    };
    Ok(TextMetrics {
        font_size: largest_size,
        bold: base_style.bold,
        italic: base_style.italic,
        font_family: base_style.font_family,
        color_argb: base_style.color_argb,
        line_height,
        space_before: format.space_before_pt.unwrap_or(0.0),
        space_after: format.space_after_pt.unwrap_or(0.0),
        lines,
        marker,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_atomic(
    block: &Block,
    geometry: &SectionGeometry,
    base_y: f32,
    styles: &[Style],
    resources: &[Resource],
    fonts: &FontBook,
    font_table: &[FontDeclaration],
) -> Result<EmittedBlock, DocsightError> {
    let margin_left = geometry.margin_left;
    let block_id = block.id;
    match &block.content {
        BlockContent::Table(_) => Err(DocsightError::BackendFailure {
            backend: "docsight-layout".to_owned(),
            message: "table emission requires measured row fragments".to_owned(),
        }),
        BlockContent::Figure(figure) => {
            let (width, height) = figure_dimensions(figure)?;
            let (total_height, figure_rect) = if let Some(anchor) = &figure.floating {
                let anchor_x = match anchor.horizontal_from.as_deref() {
                    Some("page") => 0.0,
                    _ => margin_left,
                };
                let anchor_y = match anchor.vertical_from.as_deref() {
                    Some("page") => 0.0,
                    Some("margin") => geometry.margin_top,
                    _ => base_y,
                };
                let x0 = anchor_x + anchor.offset_x_pt;
                let y0 = anchor_y + anchor.offset_y_pt;
                (0.0, Rect::new(x0, y0, x0 + width, y0 + height)?)
            } else {
                (
                    height + 12.0,
                    Rect::new(
                        margin_left,
                        base_y + 6.0,
                        margin_left + width,
                        base_y + 6.0 + height,
                    )?,
                )
            };
            let target = figure.resource_id.as_deref().and_then(|id| {
                resources
                    .iter()
                    .find(|resource| resource.name == id)
                    .map(|resource| resource.target.clone())
            });
            if let Some(target) = target {
                return Ok(EmittedBlock {
                    height: total_height,
                    runs: Vec::new(),
                    borders: Vec::new(),
                    images: vec![ImageLayout {
                        rect: figure_rect,
                        target,
                        object_id: block_id,
                    }],
                    fills: Vec::new(),
                    shapes: Vec::new(),
                    projected_shape_blocks: None,
                    warnings: Vec::new(),
                });
            }
            Err(DocsightError::MalformedDocument {
                message: format!("figure {block_id} has no resolved image resource"),
            })
        }
        BlockContent::Shape(shape) => emit_shape(
            block_id, shape, geometry, base_y, styles, resources, fonts, font_table,
        ),
        BlockContent::Unknown(_) => Ok(EmittedBlock {
            height: 24.0,
            runs: Vec::new(),
            borders: Vec::new(),
            images: Vec::new(),
            fills: Vec::new(),
            shapes: Vec::new(),
            projected_shape_blocks: None,
            warnings: Vec::new(),
        }),
        BlockContent::Paragraph(_)
        | BlockContent::Heading(_)
        | BlockContent::ListItem(_)
        | BlockContent::Note(_) => Err(DocsightError::BackendFailure {
            backend: "docsight-layout".to_owned(),
            message: format!("text block {block_id} was routed to atomic emission"),
        }),
    }
}

fn shape_geometry_kind(shape_type: &str) -> Option<ShapeGeometryKind> {
    match shape_type {
        "line" => Some(ShapeGeometryKind::Line),
        "rect" => Some(ShapeGeometryKind::Rect),
        "roundRect" => Some(ShapeGeometryKind::RoundRect),
        "ellipse" => Some(ShapeGeometryKind::Ellipse),
        _ => None,
    }
}

fn shape_atomic_height(shape: &docsight_core::ShapeBlock) -> Result<f32, DocsightError> {
    let Some(kind) = shape_geometry_kind(&shape.shape_type) else {
        return Ok(1.0);
    };
    let (Some(width), Some(height)) = (shape.width_pt, shape.height_pt) else {
        return Ok(1.0);
    };
    if !width.is_finite() || !height.is_finite() || width < 0.0 || height < 0.0 {
        return Err(DocsightError::MalformedDocument {
            message: "DOCX shape dimensions must be finite and non-negative".to_owned(),
        });
    }
    if let Some(stroke_w) = shape.stroke_width_pt
        && (!stroke_w.is_finite() || stroke_w < 0.0)
    {
        return Err(DocsightError::MalformedDocument {
            message: "DOCX shape stroke width must be finite and non-negative".to_owned(),
        });
    }
    if let Some(radius) = shape.corner_radius_pt
        && (!radius.is_finite() || radius < 0.0)
    {
        return Err(DocsightError::MalformedDocument {
            message: "DOCX shape corner radius must be finite and non-negative".to_owned(),
        });
    }
    if shape.floating.is_some() {
        return Ok(0.0);
    }
    let stroke = shape.stroke_width_pt.unwrap_or(0.75).max(0.5);
    let effective_h = match kind {
        ShapeGeometryKind::Line => height.max(stroke),
        _ => height.max(0.5),
    };
    Ok(effective_h + 8.0)
}

#[allow(clippy::too_many_arguments)]
fn emit_shape(
    block_id: ObjectId,
    shape: &docsight_core::ShapeBlock,
    geometry: &SectionGeometry,
    base_y: f32,
    styles: &[Style],
    resources: &[Resource],
    fonts: &FontBook,
    font_table: &[FontDeclaration],
) -> Result<EmittedBlock, DocsightError> {
    let Some(kind) = shape_geometry_kind(&shape.shape_type) else {
        return Ok(EmittedBlock {
            height: 1.0,
            runs: Vec::new(),
            borders: Vec::new(),
            images: Vec::new(),
            fills: Vec::new(),
            shapes: Vec::new(),
            projected_shape_blocks: None,
            warnings: Vec::new(),
        });
    };
    let (Some(width), Some(height)) = (shape.width_pt, shape.height_pt) else {
        return Ok(EmittedBlock {
            height: 1.0,
            runs: Vec::new(),
            borders: Vec::new(),
            images: Vec::new(),
            fills: Vec::new(),
            shapes: Vec::new(),
            projected_shape_blocks: None,
            warnings: Vec::new(),
        });
    };
    if !width.is_finite() || !height.is_finite() || width < 0.0 || height < 0.0 {
        return Err(DocsightError::MalformedDocument {
            message: "DOCX shape dimensions must be finite and non-negative".to_owned(),
        });
    }
    let stroke_width_pt = match shape.stroke_width_pt {
        Some(w) if w.is_finite() && w >= 0.0 => w,
        Some(_) => {
            return Err(DocsightError::MalformedDocument {
                message: "DOCX shape stroke width must be finite and non-negative".to_owned(),
            });
        }
        None => 0.75,
    };
    let corner_radius_pt = match shape.corner_radius_pt {
        Some(r) if r.is_finite() && r >= 0.0 => r,
        Some(_) => {
            return Err(DocsightError::MalformedDocument {
                message: "DOCX shape corner radius must be finite and non-negative".to_owned(),
            });
        }
        None => 0.0,
    };
    let min_box = stroke_width_pt.max(0.5);
    let (total_height, x0, y0) = if let Some(anchor) = &shape.floating {
        let anchor_x = match anchor.horizontal_from.as_deref() {
            Some("page") => 0.0,
            _ => geometry.margin_left,
        };
        let anchor_y = match anchor.vertical_from.as_deref() {
            Some("page") => 0.0,
            Some("margin") => geometry.margin_top,
            _ => base_y,
        };
        (
            0.0,
            anchor_x + anchor.offset_x_pt,
            anchor_y + anchor.offset_y_pt,
        )
    } else {
        let effective_h = match kind {
            ShapeGeometryKind::Line => height.max(min_box),
            _ => height.max(0.5),
        };
        (effective_h + 8.0, geometry.margin_left, base_y + 4.0)
    };
    let (rect, line_points) = match kind {
        ShapeGeometryKind::Line => {
            let x1 = x0 + width;
            let y1 = y0 + height;
            let half = (stroke_width_pt * 0.5).max(0.5);
            let rx0 = x0.min(x1);
            let ry0 = y0.min(y1);
            let rx1 = if (x1 - x0).abs() < min_box {
                rx0 + min_box
            } else {
                x0.max(x1)
            };
            let ry1 = if (y1 - y0).abs() < min_box {
                ry0 + min_box
            } else {
                y0.max(y1)
            };
            let box_rect = Rect::new(
                rx0,
                if (y1 - y0).abs() < min_box {
                    (y0 - half).max(0.0)
                } else {
                    ry0
                },
                rx1,
                if (y1 - y0).abs() < min_box {
                    (y0 - half).max(0.0) + min_box
                } else {
                    ry1
                },
            )?;
            (box_rect, Some((x0, y0, x1, y1)))
        }
        _ => (Rect::new(x0, y0, x0 + width, y0 + height)?, None),
    };
    let mut runs = Vec::new();
    let mut warnings = Vec::new();
    let mut projected_children = None;
    if !shape.blocks.is_empty() && kind != ShapeGeometryKind::Line {
        let pad_x = 4.0_f32.min(rect.width() * 0.2);
        let pad_y = 3.0_f32.min(rect.height() * 0.2);
        let inner_w = (rect.width() - pad_x * 2.0).max(1.0);
        let inner_geom = SectionGeometry {
            page_width: rect.x0 + pad_x + inner_w,
            margin_left: rect.x0 + pad_x,
            margin_right: 0.0,
            columns: 1,
            column_gap: 0.0,
            column_widths: None,
            column_spacings: None,
            ..geometry.clone()
        };
        let mut cursor_y = rect.y0 + pad_y;
        let clip_bottom = rect.y1 - pad_y;
        let mut clipped_textbox = false;
        let mut children = shape.blocks.clone();
        for child in &mut children {
            let measured = measure_block(child, &inner_geom, styles, resources, fonts, font_table)?;
            if let Measured::Text(text_metrics) = measured {
                let child_h = text_metrics.full_height();
                let emitted_runs = text_metrics.emit(
                    &(0..text_metrics.line_count()),
                    cursor_y,
                    fonts,
                    font_table,
                )?;
                for mut run in emitted_runs {
                    if run.bbox.y0 >= clip_bottom - 0.001 {
                        clipped_textbox = true;
                        continue;
                    }
                    if run.bbox.y1 > clip_bottom {
                        clipped_textbox = true;
                        run.bbox.y1 = clip_bottom.max(run.bbox.y0 + 0.01);
                    }
                    runs.push(run);
                }
                if rect.height() >= 0.01 {
                    let cy0 = cursor_y.clamp(rect.y0, (rect.y1 - 0.01).max(rect.y0));
                    let cy1 = (cy0 + child_h.max(0.5)).min(rect.y1).max(cy0 + 0.01);
                    child.bbox = Some(Rect::new(
                        rect.x0 + pad_x,
                        cy0,
                        (rect.x0 + pad_x + inner_w).max(rect.x0 + pad_x + 0.01),
                        cy1,
                    )?);
                }
                cursor_y += child_h;
            } else {
                warnings.push(Diagnostic {
                    code: "DOCX_SHAPE_VISUAL_OMITTED".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "non-text child block {} inside DrawingML shape {} is not visually projected",
                        child.id, block_id
                    ),
                    effect: "only textual paragraphs, headings, and list items inside a shape textbox are visually projected".to_owned(),
                    object: Some(block_id),
                    page: None,
                    occurrences: None,
                });
            }
        }
        if clipped_textbox {
            warnings.push(Diagnostic {
                code: "DOCX_SHAPE_VISUAL_OMITTED".to_owned(),
                severity: DiagnosticSeverity::Warning,
                message: format!(
                    "DrawingML shape textbox {block_id} content exceeds shape bounds and is clipped"
                ),
                effect: "textbox lines extending past the shape height are clipped to the shape interior".to_owned(),
                object: Some(block_id),
                page: None,
                occurrences: None,
            });
        }
        projected_children = Some(children);
    }
    Ok(EmittedBlock {
        height: total_height,
        runs,
        borders: Vec::new(),
        images: Vec::new(),
        fills: Vec::new(),
        shapes: vec![ShapeLayout {
            kind,
            rect,
            line_points,
            fill_argb: shape.fill_argb,
            stroke_argb: shape.stroke_argb,
            stroke_width_pt,
            corner_radius_pt,
        }],
        projected_shape_blocks: projected_children,
        warnings,
    })
}

fn find_style<'a>(styles: &'a [Style], style_id: Option<&str>) -> Option<&'a Style> {
    let id = style_id?;
    styles.iter().find(|style| style.id == id)
}

fn figure_dimensions(figure: &docsight_core::FigureBlock) -> Result<(f32, f32), DocsightError> {
    let (Some(width), Some(height)) = (figure.width_pt, figure.height_pt) else {
        return Err(DocsightError::UnsupportedFeature {
            feature: "DOCX figure without explicit dimensions".to_owned(),
        });
    };
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err(DocsightError::MalformedDocument {
            message: "DOCX figure dimensions must be finite and positive".to_owned(),
        });
    }
    Ok((width, height))
}
