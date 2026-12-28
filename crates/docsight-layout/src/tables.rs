use crate::geometry::SectionGeometry;
use crate::layout::{FillLayout, TextRunLayout};
use crate::measure::{EmittedBlock, Measured, emit_atomic, measure_block};
use docsight_core::{
    Block, BlockContent, Diagnostic, DiagnosticSeverity, DocsightError, FontDeclaration, Rect,
    Resource, Style, TableBlock,
};

pub const MAX_TABLE_ROWS: usize = 65_536;
pub const MAX_TABLE_COLUMNS: usize = 1_024;

#[derive(Clone, Debug)]
pub(crate) struct TableSummary {
    pub height: f32,
    pub header_height: f32,
    pub rows: Vec<f32>,
    pub legal_cuts: Vec<f32>,
}

impl TableSummary {
    pub fn max_legal_cut(&self, start: f32, limit: f32) -> Option<f32> {
        let upper = self.legal_cuts.partition_point(|cut| *cut <= limit);
        if upper == 0 {
            return None;
        }
        let candidate = self.legal_cuts[upper - 1];
        (candidate > start + 0.001).then_some(candidate)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TableMetrics {
    pub height: f32,
    pub header_height: f32,
    pub table: TableBlock,
    pub emitted: EmittedBlock,
    pub text_lines: Vec<(usize, usize, Rect)>,
    pub cell_offsets: Vec<usize>,
    pub block_lines: std::collections::BTreeMap<docsight_core::ObjectId, Vec<(usize, Rect)>>,
    pub warnings: Vec<Diagnostic>,
    pub fixed_floating_images: Vec<crate::layout::ImageLayout>,
    pub fixed_floating_shapes: Vec<crate::layout::ShapeLayout>,
    pub fixed_floating_runs: Vec<TextRunLayout>,
}

impl TableMetrics {
    #[cfg(test)]
    pub fn max_legal_cut(&self, start: f32, limit: f32) -> Option<f32> {
        let cuts = compute_legal_cuts(&self.emitted.runs);
        let upper = cuts.partition_point(|cut| *cut <= limit);
        if upper == 0 {
            return None;
        }
        let candidate = cuts[upper - 1];
        (candidate > start + 0.001).then_some(candidate)
    }

    pub fn cell_text_start(&self, cell: usize, y: f32) -> usize {
        self.text_lines
            .iter()
            .filter(|(index, _, bbox)| *index == cell && bbox.y0 >= y - 0.001)
            .map(|(_, start, _)| *start)
            .min()
            .unwrap_or_else(|| self.table.cells[cell].text.chars().count())
    }

    pub fn text_start(&self, y: f32) -> usize {
        self.table
            .cells
            .iter()
            .enumerate()
            .filter(|(_, cell)| cell.bbox.is_some_and(|bbox| bbox.y1 > y))
            .map(|(index, _)| self.cell_offsets[index] + self.cell_text_start(index, y))
            .min()
            .unwrap_or_else(|| {
                self.table
                    .cells
                    .iter()
                    .map(|cell| cell.text.chars().count())
                    .sum()
            })
    }
}

fn failure(message: &str) -> DocsightError {
    DocsightError::MalformedDocument {
        message: message.to_owned(),
    }
}

pub(crate) fn measure_summary(
    block: &Block,
    geometry: &SectionGeometry,
    styles: &[Style],
    resources: &[Resource],
    fonts: &docsight_fonts::FontBook,
    font_table: &[FontDeclaration],
) -> Result<TableSummary, DocsightError> {
    let mut run_spans = Vec::new();
    let (height, header_height, rows) = measure_summary_with_spans(
        block,
        geometry,
        styles,
        resources,
        fonts,
        font_table,
        &mut run_spans,
    )?;
    let legal_cuts = compute_legal_cuts_from_spans(&run_spans);
    Ok(TableSummary {
        height,
        header_height,
        rows,
        legal_cuts,
    })
}

fn measure_summary_with_spans(
    block: &Block,
    geometry: &SectionGeometry,
    styles: &[Style],
    resources: &[Resource],
    fonts: &docsight_fonts::FontBook,
    font_table: &[FontDeclaration],
    out_spans: &mut Vec<(f32, f32)>,
) -> Result<(f32, f32, Vec<f32>), DocsightError> {
    let BlockContent::Table(source) = &block.content else {
        return Err(failure("table measurement requires a table"));
    };
    let rows = usize::try_from(source.rows)
        .map_err(|_| failure("table row count exceeds platform bounds"))?;
    let columns = usize::try_from(source.columns)
        .map_err(|_| failure("table column count exceeds platform bounds"))?;
    if rows == 0 || columns == 0 {
        return Err(failure("table grid dimensions must be non-empty"));
    }
    let _ = rows
        .checked_mul(columns)
        .ok_or_else(|| failure("table grid dimensions overflow platform bounds"))?;
    let widths = match &source.column_widths_pt {
        Some(widths)
            if widths.len() == columns
                && widths.iter().all(|width| width.is_finite() && *width > 0.0) =>
        {
            let total: f32 = widths.iter().sum();
            let scale = (geometry.content_width() / total).min(1.0);
            widths
                .iter()
                .map(|width| *width * scale)
                .collect::<Vec<_>>()
        }
        Some(_) => return Err(failure("table grid widths disagree with its columns")),
        None => vec![geometry.content_width() / columns as f32; columns],
    };
    let mut row_heights = vec![8.0_f32; rows];
    let mut cell_natural_heights = Vec::with_capacity(source.cells.len());
    let mut cell_span_ranges = Vec::with_capacity(source.cells.len());
    let mut all_cell_spans: Vec<(f32, f32)> = Vec::new();
    for cell in &source.cells {
        let start = usize::try_from(cell.column)
            .map_err(|_| failure("cell column exceeds platform bounds"))?;
        let end = usize::try_from(
            cell.column
                .checked_add(cell.column_span)
                .ok_or_else(|| failure("cell column span overflows"))?,
        )
        .map_err(|_| failure("cell column span exceeds platform bounds"))?;
        let width = widths
            .get(start..end)
            .ok_or_else(|| failure("cell extends beyond table grid"))?
            .iter()
            .sum::<f32>();
        let [top, right, bottom, left] = cell.format.padding_pt;
        if cell
            .format
            .padding_pt
            .iter()
            .any(|value| !value.is_finite() || *value < 0.0)
            || width <= left + right
        {
            return Err(failure("table cell leaves no text area after margins"));
        }
        let cell_geometry = SectionGeometry {
            page_width: width,
            margin_left: left,
            margin_right: right,
            columns: 1,
            column_gap: 0.0,
            column_widths: None,
            column_spacings: None,
            ..geometry.clone()
        };
        if cell.blocks.is_empty() && !cell.text.is_empty() {
            return Err(failure("DOCX table text has no structural paragraphs"));
        }
        let span_start = all_cell_spans.len();
        let mut content_height = 0.0_f32;
        for child in &cell.blocks {
            let child_height = match &child.content {
                BlockContent::Table(_) => {
                    let nested_start = all_cell_spans.len();
                    let (nested_height, _, _) = measure_summary_with_spans(
                        child,
                        &cell_geometry,
                        styles,
                        resources,
                        fonts,
                        font_table,
                        &mut all_cell_spans,
                    )?;
                    for span in &mut all_cell_spans[nested_start..] {
                        span.0 += content_height;
                        span.1 += content_height;
                    }
                    nested_height
                }
                _ => {
                    let child_metrics =
                        measure_block(child, &cell_geometry, styles, resources, fonts, font_table)?;
                    match child_metrics {
                        Measured::Text(text) => {
                            text.collect_run_vertical_spans(content_height, &mut all_cell_spans);
                            text.full_height()
                        }
                        Measured::Table(_) => {
                            return Err(DocsightError::BackendFailure {
                                backend: "docsight-layout".to_owned(),
                                message: "unexpected nested table summary branch".to_owned(),
                            });
                        }
                        Measured::Atomic { .. } => {
                            let is_margin_float = matches!(
                                &child.content,
                                BlockContent::Figure(figure)
                                    if figure
                                        .floating
                                        .as_ref()
                                        .and_then(|anchor| anchor.horizontal_from.as_deref())
                                        == Some("margin")
                            );
                            let atomic_geometry = if is_margin_float {
                                SectionGeometry {
                                    margin_left: geometry.margin_left,
                                    ..cell_geometry.clone()
                                }
                            } else {
                                cell_geometry.clone()
                            };
                            emit_atomic(
                                child,
                                &atomic_geometry,
                                0.0,
                                styles,
                                resources,
                                fonts,
                                font_table,
                            )?
                            .height
                        }
                    }
                }
            };
            content_height += child_height;
        }
        let a =
            usize::try_from(cell.row).map_err(|_| failure("cell row exceeds platform bounds"))?;
        let b = usize::try_from(
            cell.row
                .checked_add(cell.row_span)
                .ok_or_else(|| failure("cell row span overflows"))?,
        )
        .map_err(|_| failure("cell row span exceeds platform bounds"))?;
        let span = row_heights
            .get_mut(a..b)
            .ok_or_else(|| failure("cell extends beyond table rows"))?;
        let current: f32 = span.iter().sum();
        let deficit = (content_height + top + bottom - current).max(0.0);
        if let Some(last) = span.last_mut() {
            *last += deficit;
        }
        cell_natural_heights.push(content_height);
        cell_span_ranges.push(span_start..all_cell_spans.len());
    }
    for (row_idx, row_h) in row_heights.iter_mut().enumerate() {
        if let Some(Some(spec)) = source.row_heights_pt.get(row_idx)
            && spec.height_pt.is_finite()
            && spec.height_pt > 0.0
        {
            if spec.exact {
                *row_h = spec.height_pt;
            } else {
                *row_h = row_h.max(spec.height_pt);
            }
        }
    }
    let mut boundaries = Vec::with_capacity(rows + 1);
    boundaries.push(0.0);
    let mut height = 0.0_f32;
    for row in &row_heights {
        height += *row;
        boundaries.push(height);
    }
    let header_height = if source.header_rows > 0 && source.header_rows < source.rows {
        boundaries
            .get(source.header_rows as usize)
            .copied()
            .unwrap_or(0.0)
    } else {
        0.0
    };
    for (index, cell) in source.cells.iter().enumerate() {
        let row = cell.row as usize;
        let end = (cell.row + cell.row_span) as usize;
        let available_span = boundaries[end] - boundaries[row];
        let content_plus_pad =
            cell_natural_heights[index] + cell.format.padding_pt[0] + cell.format.padding_pt[2];
        let row_is_exact = (row..end).any(|r| {
            source
                .row_heights_pt
                .get(r)
                .and_then(|s| *s)
                .is_some_and(|s| s.exact)
        });
        let slack = (available_span - content_plus_pad).max(0.0);
        let v_offset = match cell.format.vertical_alignment {
            Some(docsight_core::VerticalAlignment::Center) => slack / 2.0,
            Some(docsight_core::VerticalAlignment::Bottom) => slack,
            Some(docsight_core::VerticalAlignment::Top) | None => 0.0,
        };
        let dy = boundaries[row] + cell.format.padding_pt[0] + v_offset;
        let clip_bottom = boundaries[end];
        for &(raw_y0, raw_y1) in &all_cell_spans[cell_span_ranges[index].clone()] {
            let y0 = raw_y0 + dy;
            let mut y1 = raw_y1 + dy;
            if row_is_exact {
                if y0 >= clip_bottom - 0.001 {
                    continue;
                }
                if y1 > clip_bottom {
                    y1 = clip_bottom.max(y0 + 0.01);
                }
            }
            out_spans.push((y0, y1));
        }
    }
    Ok((height, header_height, boundaries))
}

pub(crate) fn measure(
    block: &Block,
    geometry: &SectionGeometry,
    styles: &[Style],
    resources: &[Resource],
    fonts: &docsight_fonts::FontBook,
    font_table: &[FontDeclaration],
) -> Result<TableMetrics, DocsightError> {
    let BlockContent::Table(source) = &block.content else {
        return Err(failure("table measurement requires a table"));
    };
    let rows = usize::try_from(source.rows)
        .map_err(|_| failure("table row count exceeds platform bounds"))?;
    let columns = usize::try_from(source.columns)
        .map_err(|_| failure("table column count exceeds platform bounds"))?;
    if rows == 0 || columns == 0 {
        return Err(failure("table grid dimensions must be non-empty"));
    }
    let _ = rows
        .checked_mul(columns)
        .ok_or_else(|| failure("table grid dimensions overflow platform bounds"))?;
    let widths = match &source.column_widths_pt {
        Some(widths)
            if widths.len() == columns
                && widths.iter().all(|width| width.is_finite() && *width > 0.0) =>
        {
            let total: f32 = widths.iter().sum();
            let scale = (geometry.content_width() / total).min(1.0);
            widths
                .iter()
                .map(|width| *width * scale)
                .collect::<Vec<_>>()
        }
        Some(_) => return Err(failure("table grid widths disagree with its columns")),
        None => vec![geometry.content_width() / columns as f32; columns],
    };
    let mut table = source.clone();
    let mut block_lines = std::collections::BTreeMap::new();
    let mut cell_lines = Vec::new();
    let mut row_heights = vec![8.0_f32; rows];
    let mut cell_content = Vec::with_capacity(source.cells.len());
    let mut table_warnings: Vec<Diagnostic> = Vec::new();
    let mut fixed_floating_images: Vec<crate::layout::ImageLayout> = Vec::new();
    let mut fixed_floating_shapes: Vec<crate::layout::ShapeLayout> = Vec::new();
    let mut fixed_floating_runs: Vec<TextRunLayout> = Vec::new();
    for cell in &mut table.cells {
        let start = usize::try_from(cell.column)
            .map_err(|_| failure("cell column exceeds platform bounds"))?;
        let end = usize::try_from(
            cell.column
                .checked_add(cell.column_span)
                .ok_or_else(|| failure("cell column span overflows"))?,
        )
        .map_err(|_| failure("cell column span exceeds platform bounds"))?;
        let width = widths
            .get(start..end)
            .ok_or_else(|| failure("cell extends beyond table grid"))?
            .iter()
            .sum::<f32>();
        let [top, right, bottom, left] = cell.format.padding_pt;
        if cell
            .format
            .padding_pt
            .iter()
            .any(|value| !value.is_finite() || *value < 0.0)
            || width <= left + right
        {
            return Err(failure("table cell leaves no text area after margins"));
        }
        let cell_geometry = SectionGeometry {
            page_width: width,
            margin_left: left,
            margin_right: right,
            columns: 1,
            column_gap: 0.0,
            column_widths: None,
            column_spacings: None,
            ..geometry.clone()
        };
        let mut content = EmittedBlock {
            height: 0.0,
            runs: Vec::new(),
            borders: Vec::new(),
            images: Vec::new(),
            fills: Vec::new(),
            shapes: Vec::new(),
            projected_shape_blocks: None,
            warnings: Vec::new(),
        };
        if cell.blocks.is_empty() && !cell.text.is_empty() {
            return Err(failure("DOCX table text has no structural paragraphs"));
        }
        let mut lines = Vec::new();
        let mut source_offset = 0;
        let mut has_text = false;
        for child in &mut cell.blocks {
            let child_text = child.text();
            if !child_text.is_empty() && has_text {
                source_offset += 1;
            }
            let mut child_lines = Vec::new();
            let child_metrics =
                measure_block(child, &cell_geometry, styles, resources, fonts, font_table)?;
            let mut floating_bbox_override = None;
            let emitted = match child_metrics {
                Measured::Text(text) => {
                    let mut y = content.height + text.space_before;
                    for line in &text.lines {
                        child_lines.push((
                            line.start_char,
                            Rect::new(
                                line.x,
                                y,
                                line.x + cell_geometry.content_width(),
                                y + line.height,
                            )?,
                        ));
                        y += line.height;
                    }
                    EmittedBlock {
                        height: text.full_height(),
                        runs: text.emit(&(0..text.line_count()), 0.0, fonts, font_table)?,
                        borders: Vec::new(),
                        images: Vec::new(),
                        fills: Vec::new(),
                        shapes: Vec::new(),
                        projected_shape_blocks: None,
                        warnings: Vec::new(),
                    }
                }
                Measured::Table(nested) => {
                    let nested = *nested;
                    for (cell_index, offset, bbox) in &nested.text_lines {
                        child_lines.push((
                            nested.cell_offsets[*cell_index] + offset,
                            translate(*bbox, 0.0, content.height)?,
                        ));
                    }
                    for (id, values) in nested.block_lines {
                        block_lines.insert(
                            id,
                            values
                                .into_iter()
                                .map(|(offset, bbox)| {
                                    Ok((offset, translate(bbox, 0.0, content.height)?))
                                })
                                .collect::<Result<Vec<_>, DocsightError>>()?,
                        );
                    }
                    child.content = BlockContent::Table(nested.table);
                    if let BlockContent::Table(value) = &mut child.content {
                        translate_cells(value, 0.0, content.height)?;
                    }
                    table_warnings.extend(nested.warnings);
                    fixed_floating_images.extend(nested.fixed_floating_images);
                    fixed_floating_shapes.extend(nested.fixed_floating_shapes);
                    fixed_floating_runs.extend(nested.fixed_floating_runs);
                    nested.emitted
                }
                Measured::Atomic { .. } => {
                    let is_margin_float = match &child.content {
                        BlockContent::Figure(figure) => {
                            figure
                                .floating
                                .as_ref()
                                .and_then(|anchor| anchor.horizontal_from.as_deref())
                                == Some("margin")
                        }
                        BlockContent::Shape(shape) => {
                            shape
                                .floating
                                .as_ref()
                                .and_then(|anchor| anchor.horizontal_from.as_deref())
                                == Some("margin")
                        }
                        _ => false,
                    };
                    let atomic_geometry = if is_margin_float {
                        SectionGeometry {
                            margin_left: geometry.margin_left,
                            ..cell_geometry.clone()
                        }
                    } else {
                        cell_geometry.clone()
                    };
                    let mut emitted = emit_atomic(
                        child,
                        &atomic_geometry,
                        0.0,
                        styles,
                        resources,
                        fonts,
                        font_table,
                    )?;
                    table_warnings.append(&mut emitted.warnings);
                    if let BlockContent::Figure(figure) = &child.content
                        && let Some(anchor) = &figure.floating
                    {
                        table_warnings.push(Diagnostic {
                            code: "DOCX_FLOATING_WRAP_APPROXIMATED".to_owned(),
                            severity: DiagnosticSeverity::Warning,
                            message: format!(
                                "floating figure {} with {:?} wrap is positioned at its anchor offset without text reflow",
                                child.id, anchor.wrap
                            ),
                            effect: "the image is drawn at its anchor offset; surrounding body text does not wrap around it".to_owned(),
                            object: Some(child.id),
                            page: None,
                            occurrences: None,
                        });
                        floating_bbox_override = emitted.images.first().map(|image| image.rect);
                        if matches!(anchor.horizontal_from.as_deref(), Some("page" | "margin")) {
                            fixed_floating_images.append(&mut emitted.images);
                        }
                    } else if let BlockContent::Shape(shape) = &mut child.content {
                        let is_fixed_shape = shape
                            .floating
                            .as_ref()
                            .and_then(|anchor| anchor.horizontal_from.as_deref())
                            .is_some_and(|from| from == "page" || from == "margin");
                        if let Some(mut projected_children) = emitted.projected_shape_blocks.take()
                        {
                            if !is_fixed_shape {
                                for child_block in &mut projected_children {
                                    translate_block(child_block, 0.0, content.height)?;
                                }
                            }
                            shape.blocks = projected_children;
                        }
                        if let Some(anchor) = &shape.floating {
                            table_warnings.push(Diagnostic {
                                code: "DOCX_FLOATING_WRAP_APPROXIMATED".to_owned(),
                                severity: DiagnosticSeverity::Warning,
                                message: format!(
                                    "floating shape {} with {:?} wrap is positioned at its anchor offset without text reflow",
                                    child.id, anchor.wrap
                                ),
                                effect: "the shape is drawn at its anchor offset; surrounding body text does not wrap around it".to_owned(),
                                object: Some(child.id),
                                page: None,
                                occurrences: None,
                            });
                            floating_bbox_override = emitted.shapes.first().map(|s| s.rect);
                            if is_fixed_shape {
                                fixed_floating_shapes.append(&mut emitted.shapes);
                                fixed_floating_runs.append(&mut emitted.runs);
                            }
                        }
                    }
                    emitted
                }
            };
            child.bbox = if let Some(rect) = floating_bbox_override {
                Some(rect)
            } else {
                Some(Rect::new(
                    cell_geometry.margin_left,
                    content.height,
                    cell_geometry.margin_left + cell_geometry.content_width(),
                    content.height + emitted.height.max(0.01),
                )?)
            };
            child.page = None;
            child.continuations.clear();
            for (offset, bbox) in &child_lines {
                lines.push((source_offset + offset, *bbox));
            }
            block_lines.insert(child.id, child_lines);
            if !child_text.is_empty() {
                source_offset += child_text.chars().count();
                has_text = true;
            }
            for mut run in emitted.runs {
                translate_run(&mut run, 0.0, content.height);
                content.runs.push(run);
            }
            for mut border in emitted.borders {
                border.rect = translate(border.rect, 0.0, content.height)?;
                content.borders.push(border);
            }
            for mut image in emitted.images {
                image.rect = translate(image.rect, 0.0, content.height)?;
                content.images.push(image);
            }
            for mut fill in emitted.fills {
                fill.rect = translate(fill.rect, 0.0, content.height)?;
                content.fills.push(fill);
            }
            for mut shape in emitted.shapes {
                crate::layout::translate_shape(&mut shape, 0.0, content.height)?;
                content.shapes.push(shape);
            }
            content.height += emitted.height;
        }
        let a =
            usize::try_from(cell.row).map_err(|_| failure("cell row exceeds platform bounds"))?;
        let b = usize::try_from(
            cell.row
                .checked_add(cell.row_span)
                .ok_or_else(|| failure("cell row span overflows"))?,
        )
        .map_err(|_| failure("cell row span exceeds platform bounds"))?;
        let span = row_heights
            .get_mut(a..b)
            .ok_or_else(|| failure("cell extends beyond table rows"))?;
        let current: f32 = span.iter().sum();
        let deficit = (content.height + top + bottom - current).max(0.0);
        if let Some(last) = span.last_mut() {
            *last += deficit;
        }
        cell_content.push(content);
        cell_lines.push(lines);
    }
    let mut cell_natural_heights = Vec::with_capacity(cell_content.len());
    for content in &cell_content {
        cell_natural_heights.push(content.height);
    }
    for (row_idx, row_h) in row_heights.iter_mut().enumerate() {
        if let Some(Some(spec)) = source.row_heights_pt.get(row_idx)
            && spec.height_pt.is_finite()
            && spec.height_pt > 0.0
        {
            if spec.exact {
                *row_h = spec.height_pt;
            } else {
                *row_h = row_h.max(spec.height_pt);
            }
        }
    }
    let mut boundaries = vec![0.0];
    let mut height = 0.0;
    for row in &row_heights {
        height += *row;
        boundaries.push(height);
    }
    let header_height = if source.header_rows > 0 && source.header_rows < source.rows {
        boundaries
            .get(source.header_rows as usize)
            .copied()
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let mut emitted = EmittedBlock {
        height,
        runs: Vec::new(),
        borders: Vec::new(),
        images: Vec::new(),
        fills: Vec::new(),
        shapes: Vec::new(),
        projected_shape_blocks: None,
        warnings: Vec::new(),
    };
    let mut text_lines = Vec::new();
    let mut cell_offsets = vec![0_usize; table.cells.len()];
    let mut text_offset = 0;
    for row in 0..source.rows {
        let mut in_row = false;
        for (index, cell) in source
            .cells
            .iter()
            .enumerate()
            .filter(|(_, cell)| cell.row == row)
        {
            if in_row {
                text_offset += 1;
            }
            cell_offsets[index] = text_offset;
            text_offset += cell.text.chars().count();
            in_row = true;
        }
        if row + 1 < source.rows {
            text_offset += 1;
        }
    }
    for (index, (cell, content)) in table.cells.iter_mut().zip(cell_content).enumerate() {
        let row = cell.row as usize;
        let end = (cell.row + cell.row_span) as usize;
        let x = geometry.margin_left + widths[..cell.column as usize].iter().sum::<f32>();
        let width = widths[cell.column as usize..(cell.column + cell.column_span) as usize]
            .iter()
            .sum::<f32>();
        let rect = Rect::new(x, boundaries[row], x + width, boundaries[end])?;
        cell.bbox = Some(rect);
        if let Some(color_argb) = cell.format.fill_argb {
            emitted.fills.push(FillLayout { rect, color_argb });
        }
        for (side, border) in cell.format.borders.iter().enumerate() {
            if let Some(border) = border {
                if border.width_pt <= 0.0 {
                    continue;
                }
                let width = border.width_pt;
                let rect = match side {
                    0 => Rect::new(rect.x0, rect.y0, rect.x1, rect.y0 + width)?,
                    1 => Rect::new(rect.x1 - width, rect.y0, rect.x1, rect.y1)?,
                    2 => Rect::new(rect.x0, rect.y1 - width, rect.x1, rect.y1)?,
                    _ => Rect::new(rect.x0, rect.y0, rect.x0 + width, rect.y1)?,
                };
                emitted.fills.push(FillLayout {
                    rect,
                    color_argb: border.color_argb,
                });
            }
        }
        let available_span = boundaries[end] - boundaries[row];
        let content_plus_pad =
            cell_natural_heights[index] + cell.format.padding_pt[0] + cell.format.padding_pt[2];
        let row_is_exact = (row..end).any(|r| {
            source
                .row_heights_pt
                .get(r)
                .and_then(|s| *s)
                .is_some_and(|s| s.exact)
        });
        let slack = (available_span - content_plus_pad).max(0.0);
        let v_offset = match cell.format.vertical_alignment {
            Some(docsight_core::VerticalAlignment::Center) => slack / 2.0,
            Some(docsight_core::VerticalAlignment::Bottom) => slack,
            Some(docsight_core::VerticalAlignment::Top) | None => 0.0,
        };
        let dy = boundaries[row] + cell.format.padding_pt[0] + v_offset;
        let clip_bottom = boundaries[end];
        let mut emitted_row_clip_warning = false;
        if row_is_exact && content_plus_pad > available_span + 0.001 {
            emitted_row_clip_warning = true;
            table_warnings.push(Diagnostic {
                code: "DOCX_ROW_CONTENT_CLIPPED".to_owned(),
                severity: DiagnosticSeverity::Warning,
                message: format!(
                    "table {} cell ({}, {}) content ({content_plus_pad:.2} pt) exceeds exact row height ({available_span:.2} pt)",
                    block.id,
                    cell.row + 1,
                    cell.column + 1
                ),
                effect: "content extending below the exact row bottom was clipped to the row bounds"
                    .to_owned(),
                object: Some(cell.id),
                page: None,
                occurrences: None,
            });
        }
        for (offset, bbox) in &cell_lines[index] {
            let translated = translate(*bbox, x, dy)?;
            if row_is_exact && translated.y0 >= clip_bottom - 0.001 {
                continue;
            }
            text_lines.push((index, *offset, translated));
        }
        for child in &mut cell.blocks {
            translate_block(child, x, dy)?;
            translate_block_lines(child, x, dy, &mut block_lines)?;
        }
        for mut run in content.runs {
            translate_run(&mut run, x, dy);
            if row_is_exact {
                let clipped = run.bbox.y0 >= clip_bottom - 0.001 || run.bbox.y1 > clip_bottom;
                if clipped && !emitted_row_clip_warning {
                    emitted_row_clip_warning = true;
                    table_warnings.push(Diagnostic {
                        code: "DOCX_ROW_CONTENT_CLIPPED".to_owned(),
                        severity: DiagnosticSeverity::Warning,
                        message: format!(
                            "table {} cell ({}, {}) content extends beyond exact row height ({available_span:.2} pt)",
                            block.id,
                            cell.row + 1,
                            cell.column + 1
                        ),
                        effect: "content extending below the exact row bottom was clipped to the row bounds"
                            .to_owned(),
                        object: Some(cell.id),
                        page: None,
                        occurrences: None,
                    });
                }
                if run.bbox.y0 >= clip_bottom - 0.001 {
                    continue;
                }
                if run.bbox.y1 > clip_bottom {
                    run.bbox.y1 = clip_bottom.max(run.bbox.y0 + 0.01);
                }
            }
            emitted.runs.push(run);
        }
        for mut border in content.borders {
            border.rect = translate(border.rect, x, dy)?;
            if row_is_exact {
                if border.rect.y0 >= clip_bottom {
                    continue;
                }
                border.rect.y1 = border.rect.y1.min(clip_bottom).max(border.rect.y0 + 0.01);
            }
            emitted.borders.push(border);
        }
        for mut image in content.images {
            image.rect = translate(image.rect, x, dy)?;
            if row_is_exact {
                if image.rect.y0 >= clip_bottom {
                    continue;
                }
                image.rect.y1 = image.rect.y1.min(clip_bottom).max(image.rect.y0 + 0.01);
            }
            emitted.images.push(image);
        }
        for mut fill in content.fills {
            fill.rect = translate(fill.rect, x, dy)?;
            if row_is_exact {
                if fill.rect.y0 >= clip_bottom {
                    continue;
                }
                fill.rect.y1 = fill.rect.y1.min(clip_bottom).max(fill.rect.y0 + 0.01);
            }
            emitted.fills.push(fill);
        }
        for mut shape in content.shapes {
            crate::layout::translate_shape(&mut shape, x, dy)?;
            if row_is_exact {
                let clip_top = shape.rect.y0.min(clip_bottom);
                let (clipped_opt, was_clipped) =
                    crate::layout::clip_shape_vertical(&shape, clip_top, clip_bottom)?;
                if (was_clipped || clipped_opt.is_none()) && !emitted_row_clip_warning {
                    emitted_row_clip_warning = true;
                    table_warnings.push(Diagnostic {
                        code: "DOCX_ROW_CONTENT_CLIPPED".to_owned(),
                        severity: DiagnosticSeverity::Warning,
                        message: format!(
                            "table {} cell ({}, {}) shape extends beyond exact row height ({available_span:.2} pt)",
                            block.id,
                            cell.row + 1,
                            cell.column + 1
                        ),
                        effect: "shape geometry extending below the exact row bottom was clipped or omitted"
                            .to_owned(),
                        object: Some(cell.id),
                        page: None,
                        occurrences: None,
                    });
                }
                if let Some(clipped) = clipped_opt {
                    emitted.shapes.push(clipped);
                }
            } else {
                emitted.shapes.push(shape);
            }
        }
    }
    Ok(TableMetrics {
        height,
        header_height,
        table,
        emitted,
        text_lines,
        cell_offsets,
        block_lines,
        warnings: table_warnings,
        fixed_floating_images,
        fixed_floating_shapes,
        fixed_floating_runs,
    })
}

#[cfg(test)]
fn compute_legal_cuts(runs: &[TextRunLayout]) -> Vec<f32> {
    let spans: Vec<(f32, f32)> = runs.iter().map(|run| (run.bbox.y0, run.bbox.y1)).collect();
    compute_legal_cuts_from_spans(&spans)
}

fn compute_legal_cuts_from_spans(spans: &[(f32, f32)]) -> Vec<f32> {
    if spans.is_empty() {
        return Vec::new();
    }
    let mut candidates: Vec<f32> = spans.iter().map(|&(_, y1)| y1).collect();
    candidates.sort_by(f32::total_cmp);
    candidates.dedup_by(|a, b| a.total_cmp(b).is_eq());

    let mut forbidden: Vec<(f32, f32)> = spans
        .iter()
        .filter_map(|&(y0, y1)| {
            let lo = y0 + 0.001;
            let hi = y1 - 0.001;
            (lo < hi).then_some((lo, hi))
        })
        .collect();
    forbidden.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut legal = Vec::new();
    let mut idx = 0_usize;
    let mut active_max_end = f32::NEG_INFINITY;
    for cut in candidates {
        while idx < forbidden.len() && forbidden[idx].0 < cut {
            active_max_end = active_max_end.max(forbidden[idx].1);
            idx += 1;
        }
        if cut >= active_max_end {
            legal.push(cut);
        }
    }
    legal
}

pub(crate) fn translate_run(run: &mut TextRunLayout, x: f32, y: f32) {
    run.bbox.x0 += x;
    run.bbox.x1 += x;
    run.bbox.y0 += y;
    run.bbox.y1 += y;
    run.baseline += y;
    if let Some(line) = &mut run.underline {
        line.x0 += x;
        line.x1 += x;
        line.y0 += y;
        line.y1 += y;
    }
    if let Some(line) = &mut run.strike {
        line.x0 += x;
        line.x1 += x;
        line.y0 += y;
        line.y1 += y;
    }
}

pub(crate) fn translate(rect: Rect, x: f32, y: f32) -> Result<Rect, DocsightError> {
    Rect::new(rect.x0 + x, rect.y0 + y, rect.x1 + x, rect.y1 + y)
}

fn translate_cells(table: &mut TableBlock, x: f32, y: f32) -> Result<(), DocsightError> {
    for cell in &mut table.cells {
        if let Some(rect) = cell.bbox {
            cell.bbox = Some(translate(rect, x, y)?);
        }
        for block in &mut cell.blocks {
            translate_block(block, x, y)?;
        }
    }
    Ok(())
}

fn translate_block(block: &mut Block, x: f32, y: f32) -> Result<(), DocsightError> {
    let fixed_floating = match &block.content {
        BlockContent::Figure(figure) => figure
            .floating
            .as_ref()
            .and_then(|anchor| anchor.horizontal_from.as_deref())
            .is_some_and(|from| from == "page" || from == "margin"),
        BlockContent::Shape(shape) => shape
            .floating
            .as_ref()
            .and_then(|anchor| anchor.horizontal_from.as_deref())
            .is_some_and(|from| from == "page" || from == "margin"),
        _ => false,
    };
    if !fixed_floating && let Some(rect) = block.bbox {
        block.bbox = Some(translate(rect, x, y)?);
    }
    match &mut block.content {
        BlockContent::Table(table) => {
            translate_cells(table, x, y)?;
        }
        BlockContent::Shape(shape) if !fixed_floating => {
            for child in &mut shape.blocks {
                translate_block(child, x, y)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn translate_block_lines(
    block: &Block,
    x: f32,
    y: f32,
    lines: &mut std::collections::BTreeMap<docsight_core::ObjectId, Vec<(usize, Rect)>>,
) -> Result<(), DocsightError> {
    if let Some(values) = lines.get_mut(&block.id) {
        for (_, rect) in values {
            *rect = translate(*rect, x, y)?;
        }
    }
    if let BlockContent::Table(table) = &block.content {
        for cell in &table.cells {
            for child in &cell.blocks {
                translate_block_lines(child, x, y, lines)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn clear_placements(table: &mut TableBlock) {
    for cell in &mut table.cells {
        cell.page = None;
        cell.bbox = None;
        cell.continuations.clear();
        for child in &mut cell.blocks {
            child.page = None;
            child.bbox = None;
            child.continuations.clear();
            if let BlockContent::Table(table) = &mut child.content {
                clear_placements(table);
            }
        }
    }
}

fn place(
    page: u32,
    bbox: Rect,
    offset: usize,
    primary_page: &mut Option<u32>,
    primary_bbox: &mut Option<Rect>,
    continuations: &mut Vec<docsight_core::BlockContinuation>,
) -> Result<(), DocsightError> {
    let merge = |a: Rect, b: Rect| {
        Rect::new(
            a.x0.min(b.x0),
            a.y0.min(b.y0),
            a.x1.max(b.x1),
            a.y1.max(b.y1),
        )
    };
    if primary_page.is_none() {
        *primary_page = Some(page);
        *primary_bbox = Some(bbox);
    } else if *primary_page == Some(page) {
        if let Some(previous) = primary_bbox {
            *previous = merge(*previous, bbox)?;
        }
    } else if let Some(previous) = continuations
        .last_mut()
        .filter(|previous| previous.page == page)
    {
        previous.bbox = merge(previous.bbox, bbox)?;
    } else {
        continuations.push(docsight_core::BlockContinuation {
            page,
            bbox,
            text_start_char: offset,
        });
    }
    Ok(())
}

pub(crate) struct TableFragment {
    pub page: u32,
    pub start: f32,
    pub end: f32,
    pub dx: f32,
    pub dy: f32,
}

impl TableFragment {
    fn project(&self, rect: Rect) -> Result<Option<Rect>, DocsightError> {
        let y0 = rect.y0.max(self.start);
        let y1 = rect.y1.min(self.end);
        if y1 <= y0 {
            return Ok(None);
        }
        Ok(Some(Rect::new(
            rect.x0 + self.dx,
            y0 + self.dy,
            rect.x1 + self.dx,
            y1 + self.dy,
        )?))
    }
}

pub(crate) fn project_cells(
    current: &mut TableBlock,
    source: &TableBlock,
    metrics: &TableMetrics,
    fragment: &TableFragment,
) -> Result<(), DocsightError> {
    for (cell, original) in current.cells.iter_mut().zip(&source.cells) {
        if let Some(bbox) = original
            .bbox
            .map(|rect| fragment.project(rect))
            .transpose()?
            .flatten()
        {
            let mut source_offset = 0;
            let mut has_text = false;
            let mut offset = original.text.chars().count();
            for block in &original.blocks {
                let length = block.text().chars().count();
                if length > 0 && has_text {
                    source_offset += 1;
                }
                if let Some(values) = metrics.block_lines.get(&block.id) {
                    for (start, rect) in values {
                        if rect.y0 >= fragment.start - 0.001 {
                            offset = offset.min(source_offset + start);
                        }
                    }
                }
                if length > 0 {
                    source_offset += length;
                    has_text = true;
                }
            }
            place(
                fragment.page,
                bbox,
                offset,
                &mut cell.page,
                &mut cell.bbox,
                &mut cell.continuations,
            )?;
        }
        for (child, original) in cell.blocks.iter_mut().zip(&original.blocks) {
            if matches!(original.content, BlockContent::Paragraph(_))
                && original.text().is_empty()
                && original
                    .bbox
                    .is_some_and(|bbox| bbox.y0 < fragment.start - 0.001)
            {
                continue;
            }
            if let Some(bbox) = original
                .bbox
                .map(|rect| fragment.project(rect))
                .transpose()?
                .flatten()
            {
                let offset = metrics
                    .block_lines
                    .get(&original.id)
                    .into_iter()
                    .flatten()
                    .filter(|(_, rect)| rect.y0 >= fragment.start - 0.001)
                    .map(|(offset, _)| *offset)
                    .min()
                    .unwrap_or_else(|| original.text().chars().count());
                place(
                    fragment.page,
                    bbox,
                    offset,
                    &mut child.page,
                    &mut child.bbox,
                    &mut child.continuations,
                )?;
            }
            if let (BlockContent::Table(current), BlockContent::Table(source)) =
                (&mut child.content, &original.content)
            {
                project_cells(current, source, metrics, fragment)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod fragment_tests {
    use super::*;
    use docsight_core::{BlockKind, ObjectId, ParagraphBlock, SourceSpan, TableCell};

    #[test]
    fn empty_paragraph_whitespace_does_not_create_a_zero_offset_continuation()
    -> Result<(), DocsightError> {
        let source = "/word/document.xml::body/tbl[1]/tr[1]/tc[1]/p[1]";
        let id = ObjectId::new("p", "sample", source)?;
        let paragraph_box = Rect::new(0.0, 0.0, 100.0, 20.0)?;
        let paragraph = Block {
            id,
            kind: BlockKind::Paragraph,
            page: None,
            bbox: Some(paragraph_box),
            z_index: 0,
            reading_order: 1,
            source: SourceSpan::new(source),
            confidence: 1.0,
            flags: Default::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: BlockContent::Paragraph(ParagraphBlock {
                text: String::new(),
                style_id: None,
            }),
        };
        let table = TableBlock {
            rows: 1,
            columns: 1,
            header_rows: 0,
            column_widths_pt: Some(vec![100.0]),
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
            cells: vec![TableCell {
                id: ObjectId::new("cell", "sample", "cell[1]")?,
                row: 0,
                column: 0,
                row_span: 1,
                column_span: 1,
                bbox: Some(Rect::new(0.0, 0.0, 100.0, 100.0)?),
                page: None,
                continuations: Vec::new(),
                format: Default::default(),
                text: String::new(),
                blocks: vec![paragraph],
                source: SourceSpan::new("cell[1]"),
            }],
        };
        let metrics = TableMetrics {
            height: 100.0,
            header_height: 0.0,
            table: table.clone(),
            emitted: EmittedBlock {
                height: 100.0,
                runs: Vec::new(),
                borders: Vec::new(),
                images: Vec::new(),
                fills: Vec::new(),
                shapes: Vec::new(),
                projected_shape_blocks: None,
                warnings: Vec::new(),
            },
            text_lines: Vec::new(),
            cell_offsets: vec![0],
            block_lines: std::collections::BTreeMap::from([(id, vec![(0, paragraph_box)])]),
            warnings: Vec::new(),
            fixed_floating_images: Vec::new(),
            fixed_floating_shapes: Vec::new(),
            fixed_floating_runs: Vec::new(),
        };
        let mut placed = table.clone();
        clear_placements(&mut placed);
        for (page, start, end) in [(1, 0.0, 10.0), (2, 10.0, 100.0)] {
            project_cells(
                &mut placed,
                &table,
                &metrics,
                &TableFragment {
                    page,
                    start,
                    end,
                    dx: 0.0,
                    dy: -start,
                },
            )?;
        }
        assert_eq!(placed.cells[0].continuations.len(), 1);
        assert_eq!(placed.cells[0].blocks[0].page, Some(1));
        assert!(placed.cells[0].blocks[0].continuations.is_empty());
        Ok(())
    }

    #[test]
    fn legal_cut_index_matches_naive_run_scan() -> Result<(), DocsightError> {
        let make_run = |y0: f32, y1: f32| -> Result<TextRunLayout, DocsightError> {
            Ok(TextRunLayout {
                text: "x".to_owned(),
                font_size: 10.0,
                bold: false,
                italic: false,
                font_family: "Liberation Sans".to_owned(),
                bbox: Rect::new(0.0, y0, 10.0, y1)?,
                color_argb: 0xff000000,
                baseline: y1 - 2.0,
                underline: None,
                strike: None,
                highlight_argb: None,
                rtl: false,
            })
        };
        let runs = vec![
            make_run(0.0, 12.0)?,
            make_run(4.0, 26.0)?,
            make_run(14.0, 26.0)?,
            make_run(28.0, 40.0)?,
            make_run(40.0, 52.0)?,
        ];
        let _legal = compute_legal_cuts(&runs);
        let metrics = TableMetrics {
            height: 60.0,
            header_height: 0.0,
            table: TableBlock {
                rows: 1,
                columns: 1,
                header_rows: 0,
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
                cells: Vec::new(),
            },
            emitted: EmittedBlock {
                height: 60.0,
                runs: runs.clone(),
                borders: Vec::new(),
                images: Vec::new(),
                fills: Vec::new(),
                shapes: Vec::new(),
                projected_shape_blocks: None,
                warnings: Vec::new(),
            },
            text_lines: Vec::new(),
            cell_offsets: Vec::new(),
            block_lines: std::collections::BTreeMap::new(),
            warnings: Vec::new(),
            fixed_floating_images: Vec::new(),
            fixed_floating_shapes: Vec::new(),
            fixed_floating_runs: Vec::new(),
        };
        for (start, limit) in [
            (0.0, 15.0),
            (0.0, 26.0),
            (0.0, 35.0),
            (20.0, 45.0),
            (0.0, 60.0),
        ] {
            let expected = runs
                .iter()
                .map(|run| run.bbox.y1)
                .filter(|cut| {
                    *cut > start + 0.001
                        && *cut <= limit
                        && !runs
                            .iter()
                            .any(|run| run.bbox.y0 < *cut - 0.001 && run.bbox.y1 > *cut + 0.001)
                })
                .max_by(f32::total_cmp);
            assert_eq!(metrics.max_legal_cut(start, limit), expected);
        }
        Ok(())
    }
}
