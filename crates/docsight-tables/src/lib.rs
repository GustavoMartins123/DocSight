mod alignment;

use docsight_core::{
    Block, BlockContent, BlockKind, DocsightError, LayoutFlags, ObjectId, Rect, SourceSpan,
    TableBlock, TableCell,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableDetectorKind {
    Ruled,
    Alignment,
    Structural,
}

impl std::fmt::Display for TableDetectorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

impl TableDetectorKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Ruled => "ruled",
            Self::Alignment => "alignment-v2",
            Self::Structural => "structural",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextSpanItem {
    pub text: String,
    pub bbox: Rect,
    pub font_size: f32,
    pub bold: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RulingSegment {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InferredTableCell {
    pub row: u32,
    pub column: u32,
    pub row_span: u32,
    pub column_span: u32,
    pub bbox: Option<Rect>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InferredTable {
    pub page: u32,
    pub bbox: Rect,
    pub rows: u32,
    pub columns: u32,
    pub header_rows: u32,
    pub cells: Vec<InferredTableCell>,
    pub confidence: f32,
    pub detector: TableDetectorKind,
}

impl InferredTable {
    pub fn to_table_block(&self, document_digest: &str) -> Result<TableBlock, DocsightError> {
        let cells = self
            .cells
            .iter()
            .map(|cell| {
                let cell_id = ObjectId::new(
                    "cell",
                    document_digest,
                    &format!(
                        "pdf::page[{}]::table[{:.0},{:.0}]::cell[{},{}]",
                        self.page, self.bbox.x0, self.bbox.y0, cell.row, cell.column
                    ),
                )?;
                Ok(TableCell {
                    id: cell_id,
                    row: cell.row,
                    column: cell.column,
                    row_span: cell.row_span,
                    column_span: cell.column_span,
                    bbox: cell.bbox,
                    page: None,
                    continuations: Vec::new(),
                    format: Default::default(),
                    text: cell.text.clone(),
                    blocks: Vec::new(),
                    source: SourceSpan::new(format!(
                        "pdf::page[{}]::table::cell[{},{}]",
                        self.page, cell.row, cell.column
                    )),
                })
            })
            .collect::<Result<Vec<_>, DocsightError>>()?;

        Ok(TableBlock {
            rows: self.rows,
            columns: self.columns,
            header_rows: self.header_rows,
            cells,
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: Some(self.detector.label().to_owned()),
        })
    }

    pub fn to_block(
        &self,
        document_digest: &str,
        index: usize,
        reading_order: u32,
    ) -> Result<Block, DocsightError> {
        let table_id = ObjectId::new(
            "tbl",
            document_digest,
            &format!(
                "pdf::page[{}]::table[{index}]::{:.0}_{:.0}",
                self.page, self.bbox.x0, self.bbox.y0
            ),
        )?;
        let table_block = self.to_table_block(document_digest)?;
        Ok(Block {
            id: table_id,
            kind: BlockKind::Table,
            page: Some(self.page),
            bbox: Some(self.bbox),
            z_index: 0,
            reading_order,
            source: SourceSpan::new(format!(
                "pdf::page[{}]::table[{index}]::{}",
                self.page, self.detector
            )),
            confidence: self.confidence,
            flags: LayoutFlags::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: BlockContent::Table(table_block),
        })
    }
}

pub fn detect_tables(
    page: u32,
    spans: &[TextSpanItem],
    rulings: &[RulingSegment],
    _page_width: f32,
    _page_height: f32,
) -> Result<Vec<InferredTable>, DocsightError> {
    let mut detected = Vec::new();

    let ruled_tables = detect_ruled_tables(page, spans, rulings)?;
    let mut covered_span_indices = std::collections::BTreeSet::new();

    for table in &ruled_tables {
        for (idx, span) in spans.iter().enumerate() {
            let cx = (span.bbox.x0 + span.bbox.x1) * 0.5;
            let cy = (span.bbox.y0 + span.bbox.y1) * 0.5;
            if span_in_table_cells(cx, cy, table) {
                covered_span_indices.insert(idx);
            }
        }
    }
    detected.extend(ruled_tables);

    let remaining_spans: Vec<TextSpanItem> = spans
        .iter()
        .enumerate()
        .filter(|(idx, _)| !covered_span_indices.contains(idx))
        .map(|(_, span)| span.clone())
        .collect();

    let alignment_tables = alignment::detect(page, &remaining_spans)?;
    detected.extend(alignment_tables);

    detected.sort_by(|a, b| {
        a.bbox
            .y0
            .partial_cmp(&b.bbox.y0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(detected)
}

fn span_in_table_cells(cx: f32, cy: f32, table: &InferredTable) -> bool {
    table.cells.iter().any(|cell| {
        cell.bbox
            .is_some_and(|bbox| cx >= bbox.x0 && cx <= bbox.x1 && cy >= bbox.y0 && cy <= bbox.y1)
    })
}

pub const MAX_INFERRED_TABLE_CELLS: usize = 262_144;

pub fn checked_grid_size(rows: usize, columns: usize) -> Result<(u32, u32), DocsightError> {
    checked_grid_size_with_limit(rows, columns, None)
}

pub fn checked_grid_size_with_limit(
    rows: usize,
    columns: usize,
    max_cells: Option<usize>,
) -> Result<(u32, u32), DocsightError> {
    let limit = max_cells.unwrap_or(usize::MAX);
    let err = || DocsightError::ResourceLimit {
        resource: "inferred PDF table cells".to_owned(),
        limit: limit as u64,
    };
    let cells = rows.checked_mul(columns).ok_or_else(err)?;
    if let Some(cap) = max_cells
        && cells > cap
    {
        return Err(err());
    }
    Ok((
        u32::try_from(rows).map_err(|_| err())?,
        u32::try_from(columns).map_err(|_| err())?,
    ))
}

const RULING_CONNECT_GAP_PT: f32 = 6.0;

struct SpanRowIndex {
    sorted: Vec<(f32, usize)>,
    wide: Vec<usize>,
    span_count: usize,
}

impl SpanRowIndex {
    fn new(spans: &[TextSpanItem]) -> Self {
        let mut sorted = Vec::with_capacity(spans.len());
        let mut wide = Vec::new();
        for (index, span) in spans.iter().enumerate() {
            let center_y = (span.bbox.y0 + span.bbox.y1) * 0.5;
            if center_y.is_finite() {
                sorted.push((center_y, index));
            } else {
                wide.push(index);
            }
        }
        sorted.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Self {
            sorted,
            wide,
            span_count: spans.len(),
        }
    }

    fn fill_candidates(&self, top: f32, bottom: f32, out: &mut Vec<usize>) {
        out.clear();
        if !top.is_finite() || !bottom.is_finite() {
            out.extend(0..self.span_count);
            return;
        }
        let lo = self.sorted.partition_point(|&(cy, _)| cy < top);
        let hi = self.sorted.partition_point(|&(cy, _)| cy <= bottom);
        out.extend(self.wide.iter().copied());
        out.extend(self.sorted[lo..hi].iter().map(|&(_, index)| index));
    }
}

fn detect_ruled_tables(
    page: u32,
    spans: &[TextSpanItem],
    rulings: &[RulingSegment],
) -> Result<Vec<InferredTable>, DocsightError> {
    let span_index = SpanRowIndex::new(spans);
    let mut tables = Vec::new();
    for component in segment_rulings(rulings) {
        if let Some(table) = build_ruled_table(page, spans, &span_index, &component)? {
            tables.push(table);
        }
    }
    Ok(tables)
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct RulingKey {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

fn normalize_zero_bits(value: f32) -> u32 {
    if value == 0.0 {
        0.0_f32.to_bits()
    } else {
        value.to_bits()
    }
}

impl From<&RulingSegment> for RulingKey {
    fn from(ruling: &RulingSegment) -> Self {
        Self {
            x0: normalize_zero_bits(ruling.x0),
            y0: normalize_zero_bits(ruling.y0),
            x1: normalize_zero_bits(ruling.x1),
            y1: normalize_zero_bits(ruling.y1),
        }
    }
}

fn ruling_is_finite(ruling: &RulingSegment) -> bool {
    [ruling.x0, ruling.y0, ruling.x1, ruling.y1]
        .iter()
        .all(|value| value.is_finite())
}

fn segment_rulings(rulings: &[RulingSegment]) -> Vec<Vec<RulingSegment>> {
    let count = rulings.len();
    let mut parent: Vec<usize> = (0..count).collect();
    fn find(parent: &mut [usize], index: usize) -> usize {
        let mut current = index;
        while parent[current] != current {
            parent[current] = parent[parent[current]];
            current = parent[current];
        }
        current
    }
    fn union(parent: &mut [usize], left: usize, right: usize) {
        let left_root = find(parent, left);
        let right_root = find(parent, right);
        if left_root != right_root {
            parent[left_root] = right_root;
        }
    }

    let mut groups: BTreeMap<RulingKey, usize> = BTreeMap::new();
    let mut finite_reps = Vec::new();
    let mut wide = Vec::new();
    let mut horiz_count = 0_usize;
    let mut vert_count = 0_usize;
    for (index, ruling) in rulings.iter().enumerate() {
        if ruling_is_finite(ruling) {
            if let Some(&rep) = groups.get(&ruling.into()) {
                union(&mut parent, rep, index);
            } else {
                groups.insert(ruling.into(), index);
                finite_reps.push(index);
                let dx = (ruling.x1 - ruling.x0).abs();
                let dy = (ruling.y1 - ruling.y0).abs();
                if dy <= dx {
                    horiz_count += 1;
                } else {
                    vert_count += 1;
                }
            }
        } else {
            wide.push(index);
        }
    }
    let sweep_y = horiz_count >= vert_count;
    let mut events: Vec<(f32, f32, usize)> = finite_reps
        .iter()
        .map(|&rep| {
            let r = &rulings[rep];
            let (lo, hi) = if sweep_y {
                (r.y0.min(r.y1), r.y0.max(r.y1))
            } else {
                (r.x0.min(r.x1), r.x0.max(r.x1))
            };
            (lo, hi, rep)
        })
        .collect();
    events.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.2.cmp(&b.2)));

    #[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
    struct OrdF32(u32);

    impl OrdF32 {
        fn new(value: f32) -> Self {
            let bits = value.to_bits();
            let mask = ((bits as i32) >> 31) as u32 | 0x8000_0000;
            Self(bits ^ mask)
        }
    }

    let mut active_end: BinaryHeap<Reverse<(OrdF32, usize)>> = BinaryHeap::new();
    let mut active: BTreeSet<usize> = BTreeSet::new();
    for (lo, hi, rep) in events {
        while let Some(&Reverse((end_key, expired_rep))) = active_end.peek() {
            if end_key < OrdF32::new(lo) {
                active_end.pop();
                active.remove(&expired_rep);
            } else {
                break;
            }
        }
        let current = &rulings[rep];
        for &other_rep in &active {
            if find(&mut parent, rep) != find(&mut parent, other_rep)
                && rulings_near(current, &rulings[other_rep])
            {
                union(&mut parent, rep, other_rep);
            }
        }
        active.insert(rep);
        active_end.push(Reverse((OrdF32::new(hi + RULING_CONNECT_GAP_PT), rep)));
    }
    for &left in &wide {
        for &right in finite_reps.iter().chain(wide.iter()) {
            if left != right && rulings_near(&rulings[left], &rulings[right]) {
                union(&mut parent, left, right);
            }
        }
    }

    let mut components: BTreeMap<usize, Vec<RulingSegment>> = BTreeMap::new();
    for (index, ruling) in rulings.iter().enumerate() {
        let root = find(&mut parent, index);
        components.entry(root).or_default().push(ruling.clone());
    }
    let mut grouped: Vec<Vec<RulingSegment>> = components.into_values().collect();
    grouped.sort_by(|a, b| {
        let a_key = a
            .iter()
            .map(|r| r.y0.min(r.y1))
            .fold(f32::INFINITY, f32::min);
        let b_key = b
            .iter()
            .map(|r| r.y0.min(r.y1))
            .fold(f32::INFINITY, f32::min);
        a_key
            .partial_cmp(&b_key)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    grouped
}

fn rulings_near(left: &RulingSegment, right: &RulingSegment) -> bool {
    let gap = RULING_CONNECT_GAP_PT;
    let left_x0 = left.x0.min(left.x1) - gap;
    let left_x1 = left.x0.max(left.x1) + gap;
    let left_y0 = left.y0.min(left.y1) - gap;
    let left_y1 = left.y0.max(left.y1) + gap;
    let right_x0 = right.x0.min(right.x1);
    let right_x1 = right.x0.max(right.x1);
    let right_y0 = right.y0.min(right.y1);
    let right_y1 = right.y0.max(right.y1);
    left_x0 <= right_x1 && right_x0 <= left_x1 && left_y0 <= right_y1 && right_y0 <= left_y1
}

fn build_ruled_table(
    page: u32,
    spans: &[TextSpanItem],
    span_index: &SpanRowIndex,
    component: &[RulingSegment],
) -> Result<Option<InferredTable>, DocsightError> {
    let mut h_lines: Vec<(f32, f32, f32)> = Vec::new();
    let mut v_lines: Vec<(f32, f32, f32)> = Vec::new();

    for r in component {
        let dx = (r.x1 - r.x0).abs();
        let dy = (r.y1 - r.y0).abs();
        if dy <= 2.0 && dx >= 6.0 {
            let y = (r.y0 + r.y1) * 0.5;
            let x_min = r.x0.min(r.x1);
            let x_max = r.x0.max(r.x1);
            h_lines.push((y, x_min, x_max));
        } else if dx <= 2.0 && dy >= 6.0 {
            let x = (r.x0 + r.x1) * 0.5;
            let y_min = r.y0.min(r.y1);
            let y_max = r.y0.max(r.y1);
            v_lines.push((x, y_min, y_max));
        }
    }

    if h_lines.len() < 2 || v_lines.len() < 2 {
        return Ok(None);
    }

    h_lines.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    v_lines.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

    let mut clustered_y: Vec<f32> = Vec::new();
    for (y, _, _) in &h_lines {
        if let Some(last) = clustered_y.last_mut()
            && (*y - *last).abs() <= 2.5
        {
            *last = (*last + *y) * 0.5;
            continue;
        }
        clustered_y.push(*y);
    }

    let mut clustered_x: Vec<f32> = Vec::new();
    for (x, _, _) in &v_lines {
        if let Some(last) = clustered_x.last_mut()
            && (*x - *last).abs() <= 2.5
        {
            *last = (*last + *x) * 0.5;
            continue;
        }
        clustered_x.push(*x);
    }

    if clustered_y.len() < 2 || clustered_x.len() < 2 {
        return Ok(None);
    }

    let (rows, cols) = checked_grid_size(clustered_y.len() - 1, clustered_x.len() - 1)?;

    let x0 = *clustered_x
        .first()
        .ok_or_else(|| DocsightError::MalformedDocument {
            message: "inferred table boundary is missing".to_owned(),
        })?;
    let x1 = *clustered_x
        .last()
        .ok_or_else(|| DocsightError::MalformedDocument {
            message: "inferred table boundary is missing".to_owned(),
        })?;
    let y0 = *clustered_y
        .first()
        .ok_or_else(|| DocsightError::MalformedDocument {
            message: "inferred table boundary is missing".to_owned(),
        })?;
    let y1 = *clustered_y
        .last()
        .ok_or_else(|| DocsightError::MalformedDocument {
            message: "inferred table boundary is missing".to_owned(),
        })?;

    let bbox = Rect::new(x0, y0, x1, y1)?;

    let mut cells = Vec::new();
    let mut candidate_scratch = Vec::new();
    for r in 0..rows {
        let row_top = clustered_y[r as usize];
        let row_bot = clustered_y[(r + 1) as usize];
        span_index.fill_candidates(row_top, row_bot, &mut candidate_scratch);
        let mut c = 0;
        while c < cols {
            let col_left = clustered_x[c as usize];
            let mut end_column = c + 1;
            let middle_y = (row_top + row_bot) * 0.5;
            while end_column < cols
                && !v_lines.iter().any(|(x, top, bottom)| {
                    (*x - clustered_x[end_column as usize]).abs() <= 2.5
                        && *top <= middle_y
                        && *bottom >= middle_y
                })
            {
                end_column += 1;
            }
            let col_right = clustered_x[end_column as usize];

            let cell_bbox = Some(Rect::new(col_left, row_top, col_right, row_bot)?);

            let mut cell_spans: Vec<&TextSpanItem> = candidate_scratch
                .iter()
                .filter_map(|&index| spans.get(index))
                .filter(|s| {
                    let cx = (s.bbox.x0 + s.bbox.x1) * 0.5;
                    let cy = (s.bbox.y0 + s.bbox.y1) * 0.5;
                    cx >= col_left && cx < col_right && cy >= row_top && cy < row_bot
                })
                .collect();

            cell_spans.sort_by(|a, b| {
                a.bbox
                    .y0
                    .partial_cmp(&b.bbox.y0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        a.bbox
                            .x0
                            .partial_cmp(&b.bbox.x0)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            });

            let mut cell_text = String::new();
            let mut previous: Option<&TextSpanItem> = None;
            for span in cell_spans {
                if let Some(previous) = previous {
                    let same_line = (span.bbox.y0 - previous.bbox.y0).abs()
                        < span.bbox.height().min(previous.bbox.height()) * 0.5;
                    if !same_line {
                        cell_text.push('\n');
                    } else if span.bbox.x0 - previous.bbox.x1 >= 2.0
                        && !cell_text.ends_with(char::is_whitespace)
                        && !span.text.starts_with(char::is_whitespace)
                    {
                        cell_text.push(' ');
                    }
                }
                cell_text.push_str(&span.text);
                previous = Some(span);
            }

            cells.push(InferredTableCell {
                row: r,
                column: c,
                row_span: 1,
                column_span: end_column - c,
                bbox: cell_bbox,
                text: cell_text,
            });
            c = end_column;
        }
    }

    let non_empty_cells = cells.iter().filter(|c| !c.text.trim().is_empty()).count();
    let total_cells = (rows * cols) as usize;
    if total_cells == 0 || non_empty_cells == 0 {
        return Ok(None);
    }

    let confidence = if non_empty_cells >= total_cells / 3 {
        0.991
    } else {
        0.940
    };

    Ok(Some(InferredTable {
        page,
        bbox,
        rows,
        columns: cols,
        header_rows: 1,
        cells,
        confidence,
        detector: TableDetectorKind::Ruled,
    }))
}

fn merge_contiguous_line_spans(
    spans: &[&TextSpanItem],
) -> Result<Vec<TextSpanItem>, DocsightError> {
    if spans.is_empty() {
        return Ok(Vec::new());
    }
    let mut merged: Vec<TextSpanItem> = Vec::with_capacity(spans.len());
    for &span in spans {
        if let Some(last) = merged.last_mut() {
            let gap = span.bbox.x0 - last.bbox.x1;
            let font_size = last.font_size.max(span.font_size);
            let intra_gap_limit = (font_size * 0.22).max(2.2);
            let min_negative_gap = -font_size * 0.3;
            let is_intra_word = gap <= intra_gap_limit
                && gap >= min_negative_gap
                && !last.text.ends_with(char::is_whitespace)
                && !span.text.starts_with(char::is_whitespace);
            if is_intra_word {
                last.text.push_str(&span.text);
                last.bbox = Rect::new(
                    last.bbox.x0.min(span.bbox.x0),
                    last.bbox.y0.min(span.bbox.y0),
                    last.bbox.x1.max(span.bbox.x1),
                    last.bbox.y1.max(span.bbox.y1),
                )?;
                continue;
            }
        }
        merged.push(span.clone());
    }
    Ok(merged)
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableCellChangeKind {
    Added,
    Removed,
    Modified,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TableCellSnapshot {
    pub row_span: u32,
    pub column_span: u32,
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TableCellDelta {
    pub row: u32,
    pub column: u32,
    pub kind: TableCellChangeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<TableCellSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<TableCellSnapshot>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TableDiffSummary {
    pub rows_before: u32,
    pub rows_after: u32,
    pub columns_before: u32,
    pub columns_after: u32,
    pub header_rows_before: u32,
    pub header_rows_after: u32,
    pub deltas: Vec<TableCellDelta>,
}

impl TableDiffSummary {
    pub fn format_summary(&self) -> String {
        let mut parts = Vec::new();
        if self.rows_before != self.rows_after || self.columns_before != self.columns_after {
            parts.push(format!(
                "grid {}x{} -> {}x{}",
                self.rows_before, self.columns_before, self.rows_after, self.columns_after
            ));
        }
        if self.header_rows_before != self.header_rows_after {
            parts.push(format!(
                "header_rows {} -> {}",
                self.header_rows_before, self.header_rows_after
            ));
        }
        if !self.deltas.is_empty() {
            const PREVIEW_LIMIT: usize = 5;
            let mut preview = Vec::new();
            for delta in self.deltas.iter().take(PREVIEW_LIMIT) {
                preview.push(format_cell_delta(delta));
            }
            if self.deltas.len() > PREVIEW_LIMIT {
                preview.push(format!("+{} more", self.deltas.len() - PREVIEW_LIMIT));
            }
            parts.push(format!(
                "{} cell(s) changed [{}]",
                self.deltas.len(),
                preview.join("; ")
            ));
        }
        parts.join("; ")
    }
}

fn format_cell_delta(delta: &TableCellDelta) -> String {
    match delta.kind {
        TableCellChangeKind::Added => {
            if let Some(after) = &delta.after {
                format!(
                    "r{}c{}: added (span {}x{}, \"{}\")",
                    delta.row,
                    delta.column,
                    after.row_span,
                    after.column_span,
                    escape_cell_preview(&after.text)
                )
            } else {
                format!("r{}c{}: added", delta.row, delta.column)
            }
        }
        TableCellChangeKind::Removed => {
            if let Some(before) = &delta.before {
                format!(
                    "r{}c{}: removed (span {}x{}, \"{}\")",
                    delta.row,
                    delta.column,
                    before.row_span,
                    before.column_span,
                    escape_cell_preview(&before.text)
                )
            } else {
                format!("r{}c{}: removed", delta.row, delta.column)
            }
        }
        TableCellChangeKind::Modified => match (&delta.before, &delta.after) {
            (Some(before), Some(after)) => {
                let mut details = Vec::new();
                if before.row_span != after.row_span || before.column_span != after.column_span {
                    details.push(format!(
                        "span {}x{} -> {}x{}",
                        before.row_span, before.column_span, after.row_span, after.column_span
                    ));
                }
                if before.text != after.text {
                    details.push(format!(
                        "\"{}\" -> \"{}\"",
                        escape_cell_preview(&before.text),
                        escape_cell_preview(&after.text)
                    ));
                }
                format!(
                    "r{}c{}: modified ({})",
                    delta.row,
                    delta.column,
                    details.join(", ")
                )
            }
            _ => format!("r{}c{}: modified", delta.row, delta.column),
        },
    }
}

fn escape_cell_preview(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            other => escaped.push(other),
        }
    }
    escaped
}

pub fn canonical_table_digest(table: &TableBlock) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"docsight.table.v1\0");
    hasher.update(table.rows.to_be_bytes());
    hasher.update(table.columns.to_be_bytes());
    hasher.update(table.header_rows.to_be_bytes());
    let mut cells: Vec<&TableCell> = table.cells.iter().collect();
    cells.sort_by_key(|cell| {
        (
            cell.row,
            cell.column,
            cell.row_span,
            cell.column_span,
            cell.text.as_bytes(),
        )
    });
    hasher.update((cells.len() as u64).to_be_bytes());
    for cell in cells {
        hasher.update(cell.row.to_be_bytes());
        hasher.update(cell.column.to_be_bytes());
        hasher.update(cell.row_span.to_be_bytes());
        hasher.update(cell.column_span.to_be_bytes());
        hasher.update((cell.text.len() as u64).to_be_bytes());
        hasher.update(cell.text.as_bytes());
    }
    hasher.finalize().into()
}

fn cell_sort_key(cell: &TableCell) -> (u32, u32, u32, u32, &[u8]) {
    (
        cell.row,
        cell.column,
        cell.row_span,
        cell.column_span,
        cell.text.as_bytes(),
    )
}

fn snapshot_from_cell(cell: &TableCell) -> TableCellSnapshot {
    TableCellSnapshot {
        row_span: cell.row_span,
        column_span: cell.column_span,
        text: cell.text.clone(),
    }
}

fn cells_equal(left: &TableCell, right: &TableCell) -> bool {
    left.row_span == right.row_span
        && left.column_span == right.column_span
        && left.text == right.text
}

pub fn diff_table_cells(before: &TableBlock, after: &TableBlock) -> TableDiffSummary {
    let mut before_cells: Vec<&TableCell> = before.cells.iter().collect();
    let mut after_cells: Vec<&TableCell> = after.cells.iter().collect();
    before_cells.sort_unstable_by_key(|cell| cell_sort_key(cell));
    after_cells.sort_unstable_by_key(|cell| cell_sort_key(cell));

    let mut deltas = Vec::new();
    let mut bi = 0_usize;
    let mut ai = 0_usize;
    while bi < before_cells.len() || ai < after_cells.len() {
        let coord = match (before_cells.get(bi), after_cells.get(ai)) {
            (Some(b), Some(a)) => (b.row, b.column).min((a.row, a.column)),
            (Some(b), None) => (b.row, b.column),
            (None, Some(a)) => (a.row, a.column),
            (None, None) => break,
        };
        let b_start = bi;
        while bi < before_cells.len() && (before_cells[bi].row, before_cells[bi].column) == coord {
            bi += 1;
        }
        let a_start = ai;
        while ai < after_cells.len() && (after_cells[ai].row, after_cells[ai].column) == coord {
            ai += 1;
        }
        let b_group = &before_cells[b_start..bi];
        let a_group = &after_cells[a_start..ai];
        let count = b_group.len().max(a_group.len());
        for idx in 0..count {
            match (b_group.get(idx), a_group.get(idx)) {
                (Some(prev), Some(next)) if !cells_equal(prev, next) => {
                    deltas.push(TableCellDelta {
                        row: coord.0,
                        column: coord.1,
                        kind: TableCellChangeKind::Modified,
                        before: Some(snapshot_from_cell(prev)),
                        after: Some(snapshot_from_cell(next)),
                    })
                }
                (Some(prev), None) => deltas.push(TableCellDelta {
                    row: coord.0,
                    column: coord.1,
                    kind: TableCellChangeKind::Removed,
                    before: Some(snapshot_from_cell(prev)),
                    after: None,
                }),
                (None, Some(next)) => deltas.push(TableCellDelta {
                    row: coord.0,
                    column: coord.1,
                    kind: TableCellChangeKind::Added,
                    before: None,
                    after: Some(snapshot_from_cell(next)),
                }),
                _ => {}
            }
        }
    }
    TableDiffSummary {
        rows_before: before.rows,
        rows_after: after.rows,
        columns_before: before.columns,
        columns_after: after.columns,
        header_rows_before: before.header_rows,
        header_rows_after: after.header_rows,
        deltas,
    }
}

const MAX_TABLE_EXPORT_AMPLIFICATION: u64 = 256;

fn unique_position_count_sorted(sorted: &[&TableCell]) -> u64 {
    let mut count = 0_u64;
    let mut last: Option<(u32, u32)> = None;
    for cell in sorted {
        let pos = (cell.row, cell.column);
        if last != Some(pos) {
            last = Some(pos);
            count = count.saturating_add(1);
        }
    }
    count
}

fn has_excessive_unbacked_dimensions(table: &TableBlock, unique_cells: u64) -> bool {
    let declared = u64::from(table.rows).saturating_mul(u64::from(table.columns));
    declared
        > unique_cells
            .max(1)
            .saturating_mul(MAX_TABLE_EXPORT_AMPLIFICATION)
}

fn checked_table_export_dimensions(
    table: &TableBlock,
    sorted: &[&TableCell],
) -> Result<(usize, usize), DocsightError> {
    let dims = checked_table_dimensions(table)?;
    if has_excessive_unbacked_dimensions(table, unique_position_count_sorted(sorted)) {
        return Err(DocsightError::MalformedDocument {
            message: "table declares excessive unbacked rows or columns".to_owned(),
        });
    }
    Ok(dims)
}

pub fn table_to_tsv_string(table: &TableBlock) -> String {
    if table.rows == 0 {
        return String::new();
    }
    let mut sorted: Vec<&TableCell> = table
        .cells
        .iter()
        .filter(|cell| cell.row < table.rows)
        .collect();
    sorted.sort_by_key(|cell| cell.row);
    let declared = u64::from(table.rows).saturating_mul(u64::from(table.columns));
    let excessive = if declared <= MAX_TABLE_EXPORT_AMPLIFICATION {
        false
    } else {
        let mut positions: Vec<(u32, u32)> =
            sorted.iter().map(|cell| (cell.row, cell.column)).collect();
        positions.sort_unstable();
        positions.dedup();
        has_excessive_unbacked_dimensions(table, positions.len() as u64)
    };
    let mut output = String::new();
    if excessive {
        let mut first_row = true;
        let mut idx = 0_usize;
        while idx < sorted.len() {
            let row = sorted[idx].row;
            if !first_row {
                output.push('\n');
            }
            first_row = false;
            let mut first_col = true;
            while idx < sorted.len() && sorted[idx].row == row {
                if !first_col {
                    output.push('\t');
                }
                first_col = false;
                output.push_str(&sorted[idx].text);
                idx += 1;
            }
        }
        return output;
    }
    let mut idx = 0_usize;
    for row in 0..table.rows {
        if row > 0 {
            output.push('\n');
        }
        let mut first_col = true;
        while idx < sorted.len() && sorted[idx].row == row {
            if !first_col {
                output.push('\t');
            }
            first_col = false;
            output.push_str(&sorted[idx].text);
            idx += 1;
        }
    }
    output
}

pub fn table_has_non_whitespace_text(table: &TableBlock) -> bool {
    let rows = table.rows as usize;
    table
        .cells
        .iter()
        .any(|cell| (cell.row as usize) < rows && !cell.text.trim().is_empty())
}

#[derive(Serialize)]
struct CanonicalTableJson<'a> {
    rows: u32,
    columns: u32,
    header_rows: u32,
    cells: &'a [TableCell],
    #[serde(skip_serializing_if = "Option::is_none")]
    column_widths_pt: &'a Option<Vec<f32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detector: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    geometry_status: Option<&'static str>,
}

fn canonical_table_payload(table: &TableBlock, semantic_only: bool) -> CanonicalTableJson<'_> {
    CanonicalTableJson {
        rows: table.rows,
        columns: table.columns,
        header_rows: table.header_rows,
        cells: &table.cells,
        column_widths_pt: &table.column_widths_pt,
        detector: &table.detector,
        geometry_status: semantic_only.then_some("semantic_only"),
    }
}

pub fn table_json<'a>(table: &'a TableBlock, semantic_only: bool) -> impl Serialize + 'a {
    canonical_table_payload(table, semantic_only)
}

pub fn write_table_json(
    table: &TableBlock,
    semantic_only: bool,
    out: &mut impl std::io::Write,
) -> Result<(), DocsightError> {
    let payload = canonical_table_payload(table, semantic_only);
    serde_json::to_writer(out, &payload).map_err(|error| DocsightError::MalformedDocument {
        message: error.to_string(),
    })
}

pub fn table_to_json(
    table: &TableBlock,
    semantic_only: bool,
) -> Result<serde_json::Value, DocsightError> {
    let payload = canonical_table_payload(table, semantic_only);
    serde_json::to_value(payload).map_err(|error| DocsightError::MalformedDocument {
        message: error.to_string(),
    })
}

fn checked_table_dimensions(table: &TableBlock) -> Result<(usize, usize), DocsightError> {
    let rows = usize::try_from(table.rows).map_err(|_| DocsightError::ResourceLimit {
        resource: "table rows".to_owned(),
        limit: usize::MAX as u64,
    })?;
    let columns = usize::try_from(table.columns).map_err(|_| DocsightError::ResourceLimit {
        resource: "table columns".to_owned(),
        limit: usize::MAX as u64,
    })?;
    rows.checked_mul(columns)
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "table cells".to_owned(),
            limit: usize::MAX as u64,
        })?;
    Ok((rows, columns))
}

fn table_fmt_error() -> DocsightError {
    DocsightError::MalformedDocument {
        message: "failed to format table export output".to_owned(),
    }
}

fn write_repeated_ascii(
    out: &mut impl fmt::Write,
    chunk: &str,
    mut count: usize,
) -> Result<(), DocsightError> {
    while count > 0 {
        let step = count.min(chunk.len());
        out.write_str(&chunk[..step])
            .map_err(|_| table_fmt_error())?;
        count -= step;
    }
    Ok(())
}

fn decimal_digits_usize(mut value: usize) -> usize {
    let mut digits = 1_usize;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

fn markdown_escaped_width(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut index = 0_usize;
    let mut width = 0_usize;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => {
                if bytes.get(index + 1) == Some(&b'\n') {
                    index += 2;
                } else {
                    index += 1;
                }
                width += 1;
            }
            b'\n' => {
                index += 1;
                width += 1;
            }
            b'|' => {
                index += 1;
                width += 2;
            }
            byte => {
                let step = if byte < 0x80 {
                    1
                } else if byte & 0xE0 == 0xC0 {
                    2
                } else if byte & 0xF0 == 0xE0 {
                    3
                } else {
                    4
                };
                index = index.saturating_add(step).min(bytes.len());
                width += 1;
            }
        }
    }
    width
}

fn write_markdown_escaped(out: &mut impl fmt::Write, text: &str) -> Result<(), DocsightError> {
    let mut segment_start = 0_usize;
    let bytes = text.as_bytes();
    let mut index = 0_usize;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => {
                if segment_start < index {
                    out.write_str(&text[segment_start..index])
                        .map_err(|_| table_fmt_error())?;
                }
                out.write_char(' ').map_err(|_| table_fmt_error())?;
                if bytes.get(index + 1) == Some(&b'\n') {
                    index += 2;
                } else {
                    index += 1;
                }
                segment_start = index;
            }
            b'\n' => {
                if segment_start < index {
                    out.write_str(&text[segment_start..index])
                        .map_err(|_| table_fmt_error())?;
                }
                out.write_char(' ').map_err(|_| table_fmt_error())?;
                index += 1;
                segment_start = index;
            }
            b'|' => {
                if segment_start < index {
                    out.write_str(&text[segment_start..index])
                        .map_err(|_| table_fmt_error())?;
                }
                out.write_str("\\|").map_err(|_| table_fmt_error())?;
                index += 1;
                segment_start = index;
            }
            _ => {
                index += 1;
            }
        }
    }
    if segment_start < text.len() {
        out.write_str(&text[segment_start..])
            .map_err(|_| table_fmt_error())?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct ActiveSpan {
    row_end: u32,
    col_start: u32,
    col_end: u32,
    origin_row: u32,
    origin_col: u32,
}

fn sorted_in_bounds_cells(table: &TableBlock) -> Vec<&TableCell> {
    let mut cells: Vec<&TableCell> = table
        .cells
        .iter()
        .filter(|cell| cell.row < table.rows && cell.column < table.columns)
        .collect();
    cells.sort_by_key(|cell| (cell.row, cell.column));
    cells
}

fn active_span_covering(spans: &[ActiveSpan], col: u32) -> Option<(u32, u32)> {
    spans
        .iter()
        .find(|span| span.col_start <= col && col < span.col_end)
        .map(|span| (span.origin_row, span.origin_col))
}

fn merged_label_width(origin_row: u32, origin_col: u32) -> usize {
    11_usize
        .saturating_add(decimal_digits_usize(origin_row as usize))
        .saturating_add(decimal_digits_usize(origin_col as usize))
}

fn resolve_markdown_slot<'a>(
    cell_text: Option<&'a str>,
    active_spans: &[ActiveSpan],
    active_row_span: Option<(u32, u32, u32)>,
    col: u32,
) -> Option<MarkdownSlot<'a>> {
    if let Some(text) = cell_text
        && !text.is_empty()
    {
        return Some(MarkdownSlot::Primary(text));
    }
    if let Some((origin_row, origin_col)) = active_span_covering(active_spans, col) {
        return Some(MarkdownSlot::Merged(origin_row, origin_col));
    }
    if let Some((col_end, origin_row, origin_col)) = active_row_span
        && col < col_end
    {
        return Some(MarkdownSlot::Merged(origin_row, origin_col));
    }
    cell_text.map(MarkdownSlot::Primary)
}

enum MarkdownSlot<'a> {
    Primary(&'a str),
    Merged(u32, u32),
}

fn write_markdown_separator_row(
    out: &mut impl fmt::Write,
    widths: &[usize],
) -> Result<(), DocsightError> {
    const DASHES: &str = "----------------------------------------------------------------";
    out.write_char('|').map_err(|_| table_fmt_error())?;
    for &width in widths {
        out.write_char(' ').map_err(|_| table_fmt_error())?;
        write_repeated_ascii(out, DASHES, width)?;
        out.write_str(" |").map_err(|_| table_fmt_error())?;
    }
    out.write_char('\n').map_err(|_| table_fmt_error())
}

pub fn write_table_markdown(
    table: &TableBlock,
    out: &mut impl fmt::Write,
) -> Result<(), DocsightError> {
    const SPACES: &str = "                                                                ";
    let sorted = sorted_in_bounds_cells(table);
    let (rows, columns) = checked_table_export_dimensions(table, &sorted)?;
    if columns == 0 || rows == 0 {
        return Ok(());
    }
    let mut col_widths: Vec<usize> = vec![3_usize; columns];
    let mut active_spans: Vec<ActiveSpan> = Vec::new();
    let mut row_cells: Vec<(u32, &str)> = Vec::new();
    let mut idx = 0_usize;
    for row in 0..table.rows {
        active_spans.retain(|span| span.row_end > row);
        row_cells.clear();
        let row_start = idx;
        while idx < sorted.len() && sorted[idx].row == row {
            let cell = sorted[idx];
            if let Some(last) = row_cells.last_mut().filter(|(col, _)| *col == cell.column) {
                last.1 = cell.text.as_str();
            } else {
                row_cells.push((cell.column, cell.text.as_str()));
            }
            idx += 1;
        }
        if !row_cells.is_empty() || !active_spans.is_empty() {
            let mut cell_ptr = 0_usize;
            let mut span_ptr = row_start;
            let mut active_row_span: Option<(u32, u32, u32)> = None;
            for (col_pos, width_slot) in col_widths.iter_mut().enumerate() {
                let col = col_pos as u32;
                while cell_ptr < row_cells.len() && row_cells[cell_ptr].0 < col {
                    cell_ptr += 1;
                }
                let cell_text = row_cells
                    .get(cell_ptr)
                    .filter(|(c, _)| *c == col)
                    .map(|&(_, text)| text);
                let width =
                    match resolve_markdown_slot(cell_text, &active_spans, active_row_span, col) {
                        Some(MarkdownSlot::Primary(text)) => markdown_escaped_width(text),
                        Some(MarkdownSlot::Merged(origin_row, origin_col)) => {
                            merged_label_width(origin_row, origin_col)
                        }
                        None => 0,
                    };
                *width_slot = (*width_slot).max(width);
                while span_ptr < idx && sorted[span_ptr].column <= col {
                    let cell = sorted[span_ptr];
                    if cell.column == col {
                        let col_end = cell
                            .column
                            .saturating_add(cell.column_span.max(1))
                            .min(table.columns);
                        if col_end > col.saturating_add(1)
                            && active_row_span.is_none_or(|(end, _, _)| col >= end)
                        {
                            active_row_span = Some((col_end, cell.row, cell.column));
                        }
                    }
                    span_ptr += 1;
                }
            }
            for cell in &sorted[row_start..idx] {
                let row_end = cell
                    .row
                    .saturating_add(cell.row_span.max(1))
                    .min(table.rows);
                let col_end = cell
                    .column
                    .saturating_add(cell.column_span.max(1))
                    .min(table.columns);
                if row_end > cell.row.saturating_add(1) {
                    active_spans.push(ActiveSpan {
                        row_end,
                        col_start: cell.column,
                        col_end,
                        origin_row: cell.row,
                        origin_col: cell.column,
                    });
                }
            }
        }
    }

    let header_rows = table.header_rows as usize;
    if header_rows == 0 {
        out.write_char('|').map_err(|_| table_fmt_error())?;
        for &width in &col_widths {
            out.write_char(' ').map_err(|_| table_fmt_error())?;
            write_repeated_ascii(out, SPACES, width)?;
            out.write_str(" |").map_err(|_| table_fmt_error())?;
        }
        out.write_char('\n').map_err(|_| table_fmt_error())?;
        write_markdown_separator_row(out, &col_widths)?;
    }

    let separator_after = header_rows.min(rows).saturating_sub(1);
    active_spans.clear();
    idx = 0;
    for row in 0..table.rows {
        active_spans.retain(|span| span.row_end > row);
        row_cells.clear();
        let row_start = idx;
        while idx < sorted.len() && sorted[idx].row == row {
            let cell = sorted[idx];
            if let Some(last) = row_cells.last_mut().filter(|(col, _)| *col == cell.column) {
                last.1 = cell.text.as_str();
            } else {
                row_cells.push((cell.column, cell.text.as_str()));
            }
            idx += 1;
        }
        out.write_char('|').map_err(|_| table_fmt_error())?;
        let mut cell_ptr = 0_usize;
        let mut span_ptr = row_start;
        let mut active_row_span: Option<(u32, u32, u32)> = None;
        for (col_pos, &col_width) in col_widths.iter().enumerate() {
            let col = col_pos as u32;
            while cell_ptr < row_cells.len() && row_cells[cell_ptr].0 < col {
                cell_ptr += 1;
            }
            let cell_text = row_cells
                .get(cell_ptr)
                .filter(|(c, _)| *c == col)
                .map(|&(_, text)| text);
            out.write_char(' ').map_err(|_| table_fmt_error())?;
            let cell_width =
                match resolve_markdown_slot(cell_text, &active_spans, active_row_span, col) {
                    Some(MarkdownSlot::Primary(text)) => {
                        write_markdown_escaped(out, text)?;
                        markdown_escaped_width(text)
                    }
                    Some(MarkdownSlot::Merged(origin_row, origin_col)) => {
                        write!(out, "(merged r{origin_row}c{origin_col})")
                            .map_err(|_| table_fmt_error())?;
                        merged_label_width(origin_row, origin_col)
                    }
                    None => 0,
                };
            let padding = col_width.saturating_sub(cell_width);
            write_repeated_ascii(out, SPACES, padding)?;
            out.write_str(" |").map_err(|_| table_fmt_error())?;
            while span_ptr < idx && sorted[span_ptr].column <= col {
                let cell = sorted[span_ptr];
                if cell.column == col {
                    let col_end = cell
                        .column
                        .saturating_add(cell.column_span.max(1))
                        .min(table.columns);
                    if col_end > col.saturating_add(1)
                        && active_row_span.is_none_or(|(end, _, _)| col >= end)
                    {
                        active_row_span = Some((col_end, cell.row, cell.column));
                    }
                }
                span_ptr += 1;
            }
        }
        out.write_char('\n').map_err(|_| table_fmt_error())?;
        if header_rows > 0 && row as usize == separator_after {
            write_markdown_separator_row(out, &col_widths)?;
        }
        for cell in &sorted[row_start..idx] {
            let row_end = cell
                .row
                .saturating_add(cell.row_span.max(1))
                .min(table.rows);
            let col_end = cell
                .column
                .saturating_add(cell.column_span.max(1))
                .min(table.columns);
            if row_end > cell.row.saturating_add(1) {
                active_spans.push(ActiveSpan {
                    row_end,
                    col_start: cell.column,
                    col_end,
                    origin_row: cell.row,
                    origin_col: cell.column,
                });
            }
        }
    }
    Ok(())
}

pub fn table_to_markdown(table: &TableBlock) -> Result<String, DocsightError> {
    let mut output = String::new();
    write_table_markdown(table, &mut output)?;
    Ok(output)
}

fn write_csv_cell(out: &mut impl fmt::Write, text: &str) -> Result<(), DocsightError> {
    let needs_quotes = text
        .bytes()
        .any(|byte| matches!(byte, b',' | b'"' | b'\n' | b'\r'));
    if !needs_quotes {
        return out.write_str(text).map_err(|_| table_fmt_error());
    }
    out.write_char('"').map_err(|_| table_fmt_error())?;
    let mut segment_start = 0_usize;
    for (index, byte) in text.bytes().enumerate() {
        if byte == b'"' {
            if segment_start < index {
                out.write_str(&text[segment_start..index])
                    .map_err(|_| table_fmt_error())?;
            }
            out.write_str("\"\"").map_err(|_| table_fmt_error())?;
            segment_start = index + 1;
        }
    }
    if segment_start < text.len() {
        out.write_str(&text[segment_start..])
            .map_err(|_| table_fmt_error())?;
    }
    out.write_char('"').map_err(|_| table_fmt_error())
}

pub fn write_table_csv(table: &TableBlock, out: &mut impl fmt::Write) -> Result<(), DocsightError> {
    write_delimited_table(table, ',', write_csv_cell, out)
}

fn write_delimited_table<W: fmt::Write>(
    table: &TableBlock,
    delimiter: char,
    write_cell: impl Fn(&mut W, &str) -> Result<(), DocsightError>,
    out: &mut W,
) -> Result<(), DocsightError> {
    let sorted = sorted_in_bounds_cells(table);
    let (rows, columns) = checked_table_export_dimensions(table, &sorted)?;
    if columns == 0 || rows == 0 {
        return Ok(());
    }
    let mut row_cells: Vec<(u32, &str)> = Vec::new();
    let mut idx = 0_usize;
    for row in 0..table.rows {
        row_cells.clear();
        while idx < sorted.len() && sorted[idx].row == row {
            let cell = sorted[idx];
            if let Some(last) = row_cells.last_mut().filter(|(col, _)| *col == cell.column) {
                last.1 = cell.text.as_str();
            } else {
                row_cells.push((cell.column, cell.text.as_str()));
            }
            idx += 1;
        }
        let mut cell_ptr = 0_usize;
        for col in 0..table.columns {
            if col > 0 {
                out.write_char(delimiter).map_err(|_| table_fmt_error())?;
            }
            while cell_ptr < row_cells.len() && row_cells[cell_ptr].0 < col {
                cell_ptr += 1;
            }
            if let Some(&(_, text)) = row_cells.get(cell_ptr).filter(|(c, _)| *c == col) {
                write_cell(out, text)?;
            }
        }
        out.write_char('\n').map_err(|_| table_fmt_error())?;
    }
    Ok(())
}

pub fn table_to_csv(table: &TableBlock) -> Result<String, DocsightError> {
    let mut output = String::new();
    write_table_csv(table, &mut output)?;
    Ok(output)
}

fn write_tsv_cell(out: &mut impl fmt::Write, text: &str) -> Result<(), DocsightError> {
    let mut segment_start = 0_usize;
    for (index, byte) in text.bytes().enumerate() {
        if matches!(byte, b'\t' | b'\n') {
            if segment_start < index {
                out.write_str(&text[segment_start..index])
                    .map_err(|_| table_fmt_error())?;
            }
            out.write_char(' ').map_err(|_| table_fmt_error())?;
            segment_start = index + 1;
        }
    }
    if segment_start < text.len() {
        out.write_str(&text[segment_start..])
            .map_err(|_| table_fmt_error())?;
    }
    Ok(())
}

pub fn write_table_tsv(table: &TableBlock, out: &mut impl fmt::Write) -> Result<(), DocsightError> {
    write_delimited_table(table, '\t', write_tsv_cell, out)
}

pub fn table_to_tsv(table: &TableBlock) -> Result<String, DocsightError> {
    let mut output = String::new();
    write_table_tsv(table, &mut output)?;
    Ok(output)
}

fn write_html_escaped(out: &mut impl fmt::Write, text: &str) -> Result<(), DocsightError> {
    let mut segment_start = 0_usize;
    for (index, byte) in text.bytes().enumerate() {
        let replacement = match byte {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&#39;",
            _ => continue,
        };
        if segment_start < index {
            out.write_str(&text[segment_start..index])
                .map_err(|_| table_fmt_error())?;
        }
        out.write_str(replacement).map_err(|_| table_fmt_error())?;
        segment_start = index + 1;
    }
    if segment_start < text.len() {
        out.write_str(&text[segment_start..])
            .map_err(|_| table_fmt_error())?;
    }
    Ok(())
}

pub fn write_table_html(
    table: &TableBlock,
    out: &mut impl fmt::Write,
) -> Result<(), DocsightError> {
    let sorted = sorted_in_bounds_cells(table);
    checked_table_export_dimensions(table, &sorted)?;
    out.write_str("<table>\n").map_err(|_| table_fmt_error())?;
    let mut active_spans: Vec<(u32, u32, u32)> = Vec::new();
    let mut row_cells: Vec<&TableCell> = Vec::new();
    let mut idx = 0_usize;
    for r in 0..table.rows {
        active_spans.retain(|&(row_end, _, _)| row_end > r);
        row_cells.clear();
        while idx < sorted.len() && sorted[idx].row == r {
            let cell = sorted[idx];
            if let Some(last) = row_cells
                .last_mut()
                .filter(|prev| prev.column == cell.column)
            {
                *last = cell;
            } else {
                row_cells.push(cell);
            }
            idx += 1;
        }
        out.write_str("  <tr>\n").map_err(|_| table_fmt_error())?;
        for &cell in &row_cells {
            let c = cell.column;
            if active_spans
                .iter()
                .any(|&(_, col_start, col_end)| col_start <= c && c < col_end)
            {
                continue;
            }
            let row_span = cell.row_span.max(1);
            let column_span = cell.column_span.max(1);
            row_span
                .checked_mul(column_span)
                .ok_or_else(|| DocsightError::ResourceLimit {
                    resource: "table cell span".to_owned(),
                    limit: u64::from(u32::MAX),
                })?;
            let row_end = r
                .checked_add(row_span)
                .ok_or_else(|| DocsightError::ResourceLimit {
                    resource: "table cell row span".to_owned(),
                    limit: u64::from(table.rows),
                })?
                .min(table.rows);
            let column_end = c
                .checked_add(column_span)
                .ok_or_else(|| DocsightError::ResourceLimit {
                    resource: "table cell column span".to_owned(),
                    limit: u64::from(table.columns),
                })?
                .min(table.columns);
            if row_end > r.saturating_add(1) || column_end > c.saturating_add(1) {
                active_spans.push((row_end, c, column_end));
            }
            let tag = if r < table.header_rows { "th" } else { "td" };
            write!(out, "    <{tag}").map_err(|_| table_fmt_error())?;
            if row_span > 1 {
                write!(out, " rowspan=\"{row_span}\"").map_err(|_| table_fmt_error())?;
            }
            if column_span > 1 {
                write!(out, " colspan=\"{column_span}\"").map_err(|_| table_fmt_error())?;
            }
            out.write_char('>').map_err(|_| table_fmt_error())?;
            write_html_escaped(out, &cell.text)?;
            writeln!(out, "</{tag}>").map_err(|_| table_fmt_error())?;
        }
        out.write_str("  </tr>\n").map_err(|_| table_fmt_error())?;
    }
    out.write_str("</table>\n").map_err(|_| table_fmt_error())?;
    Ok(())
}

pub fn table_to_html(table: &TableBlock) -> Result<String, DocsightError> {
    let mut output = String::new();
    write_table_html(table, &mut output)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_ruled_table() -> Result<(), Box<dyn std::error::Error>> {
        let rulings = vec![
            RulingSegment {
                x0: 20.0,
                y0: 50.0,
                x1: 200.0,
                y1: 50.0,
            },
            RulingSegment {
                x0: 20.0,
                y0: 80.0,
                x1: 200.0,
                y1: 80.0,
            },
            RulingSegment {
                x0: 20.0,
                y0: 110.0,
                x1: 200.0,
                y1: 110.0,
            },
            RulingSegment {
                x0: 20.0,
                y0: 50.0,
                x1: 20.0,
                y1: 110.0,
            },
            RulingSegment {
                x0: 110.0,
                y0: 50.0,
                x1: 110.0,
                y1: 110.0,
            },
            RulingSegment {
                x0: 200.0,
                y0: 50.0,
                x1: 200.0,
                y1: 110.0,
            },
        ];
        let spans = vec![
            TextSpanItem {
                text: "Header 1".into(),
                bbox: Rect::new(25.0, 55.0, 80.0, 75.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "Header 2".into(),
                bbox: Rect::new(115.0, 55.0, 170.0, 75.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "Val 1".into(),
                bbox: Rect::new(25.0, 85.0, 60.0, 105.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "Val 2".into(),
                bbox: Rect::new(115.0, 85.0, 150.0, 105.0)?,
                font_size: 10.0,
                bold: false,
            },
        ];

        let tables = detect_tables(1, &spans, &rulings, 300.0, 400.0)?;
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].detector, TableDetectorKind::Ruled);
        assert_eq!(tables[0].rows, 2);
        assert_eq!(tables[0].columns, 2);
        assert!(tables[0].confidence >= 0.95);
        assert_eq!(tables[0].cells[0].text, "Header 1");
        assert_eq!(tables[0].cells[3].text, "Val 2");

        let block = tables[0].to_table_block("test_digest")?;
        assert_eq!(block.rows, 2);
        assert_eq!(block.columns, 2);
        assert_eq!(
            table_to_tsv_string(&block),
            "Header 1\tHeader 2\nVal 1\tVal 2"
        );

        let md = table_to_markdown(&block)?;
        assert!(md.contains("Header 1"));
        assert!(md.contains("Val 2"));
        Ok(())
    }

    #[test]
    fn detects_alignment_table() -> Result<(), Box<dyn std::error::Error>> {
        let spans = vec![
            TextSpanItem {
                text: "Item".into(),
                bbox: Rect::new(30.0, 50.0, 60.0, 62.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "Qty".into(),
                bbox: Rect::new(100.0, 50.0, 120.0, 62.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "Price".into(),
                bbox: Rect::new(170.0, 50.0, 200.0, 62.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "Apples".into(),
                bbox: Rect::new(30.0, 70.0, 70.0, 82.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "10".into(),
                bbox: Rect::new(100.0, 70.0, 115.0, 82.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "$5.00".into(),
                bbox: Rect::new(170.0, 70.0, 205.0, 82.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "Bananas".into(),
                bbox: Rect::new(30.0, 90.0, 75.0, 102.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "20".into(),
                bbox: Rect::new(100.0, 90.0, 115.0, 102.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "$8.00".into(),
                bbox: Rect::new(170.0, 90.0, 205.0, 102.0)?,
                font_size: 10.0,
                bold: false,
            },
        ];

        let tables = detect_tables(1, &spans, &[], 300.0, 400.0)?;
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].detector, TableDetectorKind::Alignment);
        assert_eq!(tables[0].rows, 3);
        assert_eq!(tables[0].columns, 3);
        assert!(tables[0].confidence >= 0.85);

        let block = tables[0].to_table_block("test_digest")?;
        let csv = table_to_csv(&block)?;
        assert!(csv.contains("Apples,10,$5.00"));
        Ok(())
    }

    #[test]
    fn alignment_joins_contiguous_glyphs_without_spaces() -> Result<(), Box<dyn std::error::Error>>
    {
        let spans = vec![
            TextSpanItem {
                text: "Q".into(),
                bbox: Rect::new(100.0, 50.0, 108.0, 62.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "t".into(),
                bbox: Rect::new(108.0, 50.0, 113.0, 62.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "y".into(),
                bbox: Rect::new(113.0, 50.0, 121.0, 62.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "Item".into(),
                bbox: Rect::new(30.0, 50.0, 60.0, 62.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "Apples".into(),
                bbox: Rect::new(30.0, 70.0, 70.0, 82.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "Q".into(),
                bbox: Rect::new(100.0, 70.0, 108.0, 82.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "t".into(),
                bbox: Rect::new(108.0, 70.0, 113.0, 82.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "y".into(),
                bbox: Rect::new(113.0, 70.0, 121.0, 82.0)?,
                font_size: 10.0,
                bold: false,
            },
        ];
        let tables = detect_tables(1, &spans, &[], 300.0, 400.0)?;
        assert_eq!(tables.len(), 1);
        let qty_texts: Vec<&str> = tables[0]
            .cells
            .iter()
            .filter(|cell| cell.row == 0 && cell.column == 1)
            .map(|cell| cell.text.as_str())
            .collect();
        assert_eq!(qty_texts, vec!["Qty"]);
        Ok(())
    }

    #[test]
    fn alignment_assigns_straddling_run_to_a_single_column()
    -> Result<(), Box<dyn std::error::Error>> {
        let spans = vec![
            TextSpanItem {
                text: "Description".into(),
                bbox: Rect::new(30.0, 50.0, 95.0, 62.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "Amount".into(),
                bbox: Rect::new(90.0, 50.0, 140.0, 62.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "Widget".into(),
                bbox: Rect::new(30.0, 70.0, 80.0, 82.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "$9.00".into(),
                bbox: Rect::new(100.0, 70.0, 140.0, 82.0)?,
                font_size: 10.0,
                bold: false,
            },
        ];
        let tables = detect_tables(1, &spans, &[], 300.0, 400.0)?;
        assert_eq!(tables.len(), 1);
        let occurrences = tables[0]
            .cells
            .iter()
            .filter(|cell| cell.text.contains("Amount"))
            .count();
        assert_eq!(occurrences, 1);
        Ok(())
    }

    #[test]
    fn ruled_cell_join_uses_paragraph_gap_threshold() -> Result<(), Box<dyn std::error::Error>> {
        let rulings = vec![
            RulingSegment {
                x0: 20.0,
                y0: 50.0,
                x1: 200.0,
                y1: 50.0,
            },
            RulingSegment {
                x0: 20.0,
                y0: 110.0,
                x1: 200.0,
                y1: 110.0,
            },
            RulingSegment {
                x0: 20.0,
                y0: 50.0,
                x1: 20.0,
                y1: 110.0,
            },
            RulingSegment {
                x0: 200.0,
                y0: 50.0,
                x1: 200.0,
                y1: 110.0,
            },
        ];
        let spans = vec![
            TextSpanItem {
                text: "AB".into(),
                bbox: Rect::new(25.0, 60.0, 45.0, 72.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "CD".into(),
                bbox: Rect::new(46.0, 60.0, 66.0, 72.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "EF".into(),
                bbox: Rect::new(70.0, 60.0, 90.0, 72.0)?,
                font_size: 10.0,
                bold: false,
            },
        ];
        let tables = detect_tables(1, &spans, &rulings, 300.0, 400.0)?;
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].cells[0].text, "ABCD EF");
        Ok(())
    }

    #[test]
    fn ordinary_word_spacing_does_not_define_twenty_two_columns()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut spans = Vec::new();
        for row in 0..3_u32 {
            let y0 = 50.0 + row as f32 * 20.0;
            for column in 0..22_u32 {
                let x0 = 10.0 + column as f32 * 15.0;
                spans.push(TextSpanItem {
                    text: format!("c{column}"),
                    bbox: Rect::new(x0, y0, x0 + 10.0, y0 + 12.0)?,
                    font_size: 10.0,
                    bold: false,
                });
            }
        }
        let tables = detect_tables(1, &spans, &[], 500.0, 400.0)?;
        assert!(tables.is_empty());
        Ok(())
    }

    #[test]
    fn alignment_does_not_fragment_habilidades() -> Result<(), Box<dyn std::error::Error>> {
        let spans = vec![
            TextSpanItem {
                text: "HABILID".into(),
                bbox: Rect::new(30.0, 50.0, 75.0, 62.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "ADES".into(),
                bbox: Rect::new(75.5, 50.0, 105.0, 62.0)?,
                font_size: 10.0,
                bold: false,
            },
        ];
        let tables = detect_tables(1, &spans, &[], 300.0, 400.0)?;
        assert!(tables.is_empty());
        Ok(())
    }

    #[test]
    fn alignment_does_not_fragment_educacao_with_accents() -> Result<(), Box<dyn std::error::Error>>
    {
        let spans = vec![
            TextSpanItem {
                text: "ED".into(),
                bbox: Rect::new(30.0, 50.0, 45.0, 62.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "UCAÇÃO".into(),
                bbox: Rect::new(45.5, 50.0, 95.0, 62.0)?,
                font_size: 10.0,
                bold: false,
            },
        ];
        let tables = detect_tables(1, &spans, &[], 300.0, 400.0)?;
        assert!(tables.is_empty());
        Ok(())
    }

    #[test]
    fn alignment_preserves_spaces_between_words() -> Result<(), Box<dyn std::error::Error>> {
        let spans = [
            TextSpanItem {
                text: "PRIMEIRA".into(),
                bbox: Rect::new(30.0, 50.0, 80.0, 62.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "SEGUNDA".into(),
                bbox: Rect::new(85.0, 50.0, 135.0, 62.0)?,
                font_size: 10.0,
                bold: false,
            },
        ];
        let refs: Vec<&TextSpanItem> = spans.iter().collect();
        let merged = merge_contiguous_line_spans(&refs)?;
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].text, "PRIMEIRA");
        assert_eq!(merged[1].text, "SEGUNDA");
        Ok(())
    }

    #[test]
    fn alignment_preserves_distinct_columns() -> Result<(), Box<dyn std::error::Error>> {
        let spans = vec![
            TextSpanItem {
                text: "Nome".into(),
                bbox: Rect::new(30.0, 50.0, 60.0, 62.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "Cargo".into(),
                bbox: Rect::new(120.0, 50.0, 150.0, 62.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "Alice".into(),
                bbox: Rect::new(30.0, 70.0, 60.0, 82.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "Dev".into(),
                bbox: Rect::new(120.0, 70.0, 140.0, 82.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "Bob".into(),
                bbox: Rect::new(30.0, 90.0, 50.0, 102.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "QA".into(),
                bbox: Rect::new(120.0, 90.0, 135.0, 102.0)?,
                font_size: 10.0,
                bold: false,
            },
        ];
        let tables = detect_tables(1, &spans, &[], 300.0, 400.0)?;
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].columns, 2);
        assert_eq!(tables[0].rows, 3);
        let block = tables[0].to_table_block("test_digest")?;
        let csv = table_to_csv(&block)?;
        assert!(csv.contains("Alice,Dev"));
        assert!(csv.contains("Bob,QA"));
        Ok(())
    }

    #[test]
    fn alignment_detects_unruled_table_with_slightly_irregular_spacing()
    -> Result<(), Box<dyn std::error::Error>> {
        let spans = vec![
            TextSpanItem {
                text: "ColA".into(),
                bbox: Rect::new(30.0, 50.0, 60.0, 62.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "ColB".into(),
                bbox: Rect::new(101.5, 49.8, 131.0, 61.8)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "ColC".into(),
                bbox: Rect::new(170.2, 50.1, 200.0, 62.1)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "ValA1".into(),
                bbox: Rect::new(30.5, 70.2, 62.0, 82.2)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "ValB1".into(),
                bbox: Rect::new(100.0, 70.0, 130.0, 82.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "ValC1".into(),
                bbox: Rect::new(169.5, 69.8, 199.0, 81.8)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "ValA2".into(),
                bbox: Rect::new(29.8, 90.0, 61.5, 102.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "ValB2".into(),
                bbox: Rect::new(100.8, 90.2, 130.5, 102.2)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "ValC2".into(),
                bbox: Rect::new(170.0, 90.1, 200.0, 102.1)?,
                font_size: 10.0,
                bold: false,
            },
        ];
        let tables = detect_tables(1, &spans, &[], 300.0, 400.0)?;
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].columns, 3);
        assert_eq!(tables[0].rows, 3);
        assert_eq!(tables[0].detector, TableDetectorKind::Alignment);
        Ok(())
    }

    #[test]
    fn alignment_handles_different_font_sizes() -> Result<(), Box<dyn std::error::Error>> {
        let large_spans = [
            TextSpanItem {
                text: "TITU".into(),
                bbox: Rect::new(30.0, 50.0, 80.0, 68.0)?,
                font_size: 16.0,
                bold: true,
            },
            TextSpanItem {
                text: "LO".into(),
                bbox: Rect::new(82.5, 50.0, 110.0, 68.0)?,
                font_size: 16.0,
                bold: true,
            },
        ];
        let refs: Vec<&TextSpanItem> = large_spans.iter().collect();
        let merged_large = merge_contiguous_line_spans(&refs)?;
        assert_eq!(merged_large.len(), 1);
        assert_eq!(merged_large[0].text, "TITULO");

        let small_spans = [
            TextSpanItem {
                text: "SUB".into(),
                bbox: Rect::new(30.0, 50.0, 50.0, 58.0)?,
                font_size: 8.0,
                bold: false,
            },
            TextSpanItem {
                text: "TITULO".into(),
                bbox: Rect::new(51.2, 50.0, 85.0, 58.0)?,
                font_size: 8.0,
                bold: false,
            },
        ];
        let refs: Vec<&TextSpanItem> = small_spans.iter().collect();
        let merged_small = merge_contiguous_line_spans(&refs)?;
        assert_eq!(merged_small.len(), 1);
        assert_eq!(merged_small[0].text, "SUBTITULO");
        Ok(())
    }

    #[test]
    fn merge_contiguous_line_spans_rejects_invalid_rect() {
        let spans = [
            TextSpanItem {
                text: "Hel".into(),
                bbox: Rect {
                    x0: 10.0,
                    y0: 20.0,
                    x1: 30.0,
                    y1: 20.0,
                },
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "lo".into(),
                bbox: Rect {
                    x0: 30.5,
                    y0: 20.0,
                    x1: 45.0,
                    y1: 20.0,
                },
                font_size: 10.0,
                bold: false,
            },
        ];
        let refs: Vec<&TextSpanItem> = spans.iter().collect();
        assert!(matches!(
            merge_contiguous_line_spans(&refs),
            Err(DocsightError::InvalidArgument { .. })
        ));
    }
}

#[cfg(test)]
mod alignment_evidence_tests {
    use super::*;

    fn span(
        text: &str,
        x: f32,
        y: f32,
        width: f32,
        bold: bool,
    ) -> Result<TextSpanItem, DocsightError> {
        Ok(TextSpanItem {
            text: text.to_owned(),
            bbox: Rect::new(x, y, x + width, y + 12.0)?,
            font_size: 10.0,
            bold,
        })
    }

    #[test]
    fn centered_title_and_subtitle_are_not_a_table() -> Result<(), DocsightError> {
        let spans = vec![
            span("Field", 150.0, 50.0, 25.0, true)?,
            span("Guide", 180.0, 50.0, 30.0, true)?,
            span("A", 100.0, 70.0, 6.0, false)?,
            span("practical", 111.0, 70.0, 42.0, false)?,
            span("reference", 158.0, 70.0, 50.0, false)?,
            span("for", 213.0, 70.0, 15.0, false)?,
            span("visitors", 233.0, 70.0, 40.0, false)?,
        ];
        assert!(detect_tables(1, &spans, &[], 400.0, 500.0)?.is_empty());
        Ok(())
    }

    #[test]
    fn unrelated_fragment_starts_do_not_define_columns() -> Result<(), DocsightError> {
        let spans = vec![
            span("North", 30.0, 50.0, 25.0, false)?,
            span("entrance", 160.0, 50.0, 40.0, false)?,
            span("Open", 75.0, 70.0, 20.0, false)?,
            span("daily", 215.0, 70.0, 25.0, false)?,
        ];
        assert!(detect_tables(1, &spans, &[], 400.0, 500.0)?.is_empty());
        Ok(())
    }

    #[test]
    fn right_aligned_values_keep_one_column_without_an_invented_header() -> Result<(), DocsightError>
    {
        let spans = vec![
            span("North", 30.0, 50.0, 25.0, false)?,
            span("1", 195.0, 50.0, 5.0, false)?,
            span("South", 30.0, 70.0, 25.0, false)?,
            span("12000", 175.0, 70.0, 25.0, false)?,
            span("East", 30.0, 90.0, 20.0, false)?,
            span("600", 185.0, 90.0, 15.0, false)?,
        ];
        let tables = detect_tables(1, &spans, &[], 400.0, 500.0)?;
        assert_eq!(tables.len(), 1);
        assert_eq!((tables[0].rows, tables[0].columns), (3, 2));
        assert_eq!(tables[0].header_rows, 0);
        assert_eq!(tables[0].cells[3].text, "12000");
        Ok(())
    }

    #[test]
    fn short_textual_grid_without_header_requires_review() -> Result<(), DocsightError> {
        let spans = vec![
            span("North", 30.0, 50.0, 25.0, false)?,
            span("Open", 160.0, 50.0, 20.0, false)?,
            span("South", 30.0, 70.0, 25.0, false)?,
            span("Closed", 160.0, 70.0, 30.0, false)?,
        ];
        let tables = detect_tables(1, &spans, &[], 400.0, 500.0)?;
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].header_rows, 0);
        assert!(tables[0].confidence < 0.70);
        Ok(())
    }

    #[test]
    fn multiword_cells_keep_spaces_and_real_gutters() -> Result<(), DocsightError> {
        let spans = vec![
            span("Site", 30.0, 50.0, 20.0, true)?,
            span("name", 55.0, 50.0, 20.0, true)?,
            span("Status", 160.0, 50.0, 30.0, true)?,
            span("North", 30.0, 70.0, 25.0, false)?,
            span("building", 60.0, 70.0, 40.0, false)?,
            span("Open", 160.0, 70.0, 20.0, false)?,
        ];
        let tables = detect_tables(1, &spans, &[], 400.0, 500.0)?;
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].columns, 2);
        assert_eq!(tables[0].cells[0].text, "Site name");
        assert_eq!(tables[0].cells[2].text, "North building");
        assert_eq!(tables[0].header_rows, 1);
        Ok(())
    }

    #[test]
    fn newspaper_columns_are_not_a_tabular_grid() -> Result<(), DocsightError> {
        let mut spans = Vec::new();
        for row in 0..4 {
            let y = 50.0 + row as f32 * 14.0;
            for x in [30.0, 240.0] {
                spans.push(span(
                    "The visitors walked through the quiet garden",
                    x,
                    y,
                    180.0,
                    false,
                )?);
            }
        }
        assert!(detect_tables(1, &spans, &[], 500.0, 500.0)?.is_empty());
        Ok(())
    }
}

#[cfg(test)]
mod inference_limit_tests {
    use super::*;

    #[test]
    fn inferred_grid_budget_checks_boundaries_and_overflow() -> Result<(), DocsightError> {
        assert_eq!(
            checked_grid_size_with_limit(
                1,
                MAX_INFERRED_TABLE_CELLS - 1,
                Some(MAX_INFERRED_TABLE_CELLS),
            )?
            .1,
            262_143
        );
        assert_eq!(checked_grid_size(512, 512)?, (512, 512));
        assert!(checked_grid_size(1, MAX_INFERRED_TABLE_CELLS + 1).is_ok());
        assert!(matches!(
            checked_grid_size_with_limit(
                1,
                MAX_INFERRED_TABLE_CELLS + 1,
                Some(MAX_INFERRED_TABLE_CELLS),
            ),
            Err(DocsightError::ResourceLimit { resource, limit }) if resource == "inferred PDF table cells" && limit == 262_144
        ));
        assert!(matches!(
            checked_grid_size(usize::MAX, 2),
            Err(DocsightError::ResourceLimit { resource, .. }) if resource == "inferred PDF table cells"
        ));
        Ok(())
    }
}

#[cfg(test)]
mod canonical_digest_tests {
    use super::*;

    fn make_cell(row: u32, column: u32, row_span: u32, column_span: u32, text: &str) -> TableCell {
        TableCell {
            id: ObjectId::new("cell", "0", &format!("r{row}c{column}")).unwrap_or(ObjectId::EMPTY),
            row,
            column,
            row_span,
            column_span,
            bbox: None,
            page: None,
            continuations: Vec::new(),
            format: Default::default(),
            text: text.to_owned(),
            blocks: Vec::new(),
            source: SourceSpan::new(format!("table::cell[{row},{column}]")),
        }
    }

    fn make_table(rows: u32, columns: u32, header_rows: u32, cells: Vec<TableCell>) -> TableBlock {
        TableBlock {
            rows,
            columns,
            header_rows,
            cells,
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        }
    }

    #[test]
    fn canonical_digest_is_order_independent_and_distinguishes_all_structural_fields() {
        let base = make_table(
            2,
            2,
            1,
            vec![
                make_cell(0, 0, 1, 1, "Alpha"),
                make_cell(0, 1, 1, 1, "Beta"),
            ],
        );
        let reordered = make_table(
            2,
            2,
            1,
            vec![
                make_cell(0, 1, 1, 1, "Beta"),
                make_cell(0, 0, 1, 1, "Alpha"),
            ],
        );
        assert_eq!(
            canonical_table_digest(&base),
            canonical_table_digest(&reordered)
        );
        assert!(diff_table_cells(&base, &reordered).deltas.is_empty());

        let shifted = make_table(
            2,
            2,
            1,
            vec![
                make_cell(0, 0, 1, 1, "Alpha"),
                make_cell(1, 1, 1, 1, "Beta"),
            ],
        );
        assert_ne!(
            canonical_table_digest(&base),
            canonical_table_digest(&shifted)
        );
        let shifted_diff = diff_table_cells(&base, &shifted);
        assert_eq!(shifted_diff.deltas.len(), 2);
        assert_eq!(shifted_diff.deltas[0].kind, TableCellChangeKind::Removed);
        assert_eq!(
            (shifted_diff.deltas[0].row, shifted_diff.deltas[0].column),
            (0, 1)
        );
        assert_eq!(shifted_diff.deltas[1].kind, TableCellChangeKind::Added);
        assert_eq!(
            (shifted_diff.deltas[1].row, shifted_diff.deltas[1].column),
            (1, 1)
        );

        let with_empty = make_table(
            2,
            2,
            1,
            vec![
                make_cell(0, 0, 1, 1, "Alpha"),
                make_cell(0, 1, 1, 1, "Beta"),
                make_cell(1, 0, 1, 1, ""),
            ],
        );
        assert_ne!(
            canonical_table_digest(&base),
            canonical_table_digest(&with_empty)
        );
        let empty_diff = diff_table_cells(&base, &with_empty);
        assert_eq!(empty_diff.deltas.len(), 1);
        assert_eq!(empty_diff.deltas[0].kind, TableCellChangeKind::Added);
        assert_eq!(
            (empty_diff.deltas[0].row, empty_diff.deltas[0].column),
            (1, 0)
        );

        let row_spanned = make_table(
            2,
            2,
            1,
            vec![
                make_cell(0, 0, 2, 1, "Alpha"),
                make_cell(0, 1, 1, 1, "Beta"),
            ],
        );
        let col_spanned = make_table(
            2,
            2,
            1,
            vec![
                make_cell(0, 0, 1, 2, "Alpha"),
                make_cell(0, 1, 1, 1, "Beta"),
            ],
        );
        assert_ne!(
            canonical_table_digest(&base),
            canonical_table_digest(&row_spanned)
        );
        assert_ne!(
            canonical_table_digest(&base),
            canonical_table_digest(&col_spanned)
        );
        assert_ne!(
            canonical_table_digest(&row_spanned),
            canonical_table_digest(&col_spanned)
        );

        let header_changed = make_table(
            2,
            2,
            0,
            vec![
                make_cell(0, 0, 1, 1, "Alpha"),
                make_cell(0, 1, 1, 1, "Beta"),
            ],
        );
        assert_ne!(
            canonical_table_digest(&base),
            canonical_table_digest(&header_changed)
        );
        assert_eq!(
            diff_table_cells(&base, &header_changed).format_summary(),
            "header_rows 1 -> 0"
        );

        let tab_in_cell = make_table(2, 2, 1, vec![make_cell(0, 0, 1, 1, "Alpha\tBeta")]);
        let newline_in_cell = make_table(2, 2, 1, vec![make_cell(0, 0, 1, 1, "Alpha\nBeta")]);
        let two_rows = make_table(
            2,
            2,
            1,
            vec![
                make_cell(0, 0, 1, 1, "Alpha"),
                make_cell(1, 0, 1, 1, "Beta"),
            ],
        );
        assert_ne!(
            canonical_table_digest(&base),
            canonical_table_digest(&tab_in_cell)
        );
        assert_ne!(
            canonical_table_digest(&tab_in_cell),
            canonical_table_digest(&newline_in_cell)
        );
        assert_ne!(
            canonical_table_digest(&newline_in_cell),
            canonical_table_digest(&two_rows)
        );

        let cased = make_table(
            2,
            2,
            1,
            vec![
                make_cell(0, 0, 1, 1, "alpha"),
                make_cell(0, 1, 1, 1, "Beta"),
            ],
        );
        assert_ne!(
            canonical_table_digest(&base),
            canonical_table_digest(&cased)
        );

        let dup_before = make_table(
            1,
            1,
            0,
            vec![make_cell(0, 0, 1, 1, "One"), make_cell(0, 0, 1, 1, "Two")],
        );
        let dup_after = make_table(
            1,
            1,
            0,
            vec![make_cell(0, 0, 1, 1, "One"), make_cell(0, 0, 1, 1, "Three")],
        );
        let dup_diff = diff_table_cells(&dup_before, &dup_after);
        assert_eq!(dup_diff.deltas.len(), 1);
        assert_eq!(dup_diff.deltas[0].kind, TableCellChangeKind::Modified);
        let summary = diff_table_cells(&base, &tab_in_cell).format_summary();
        assert!(summary.contains("\\t"), "{summary}");
    }

    #[test]
    fn ruling_key_normalizes_negative_zero() {
        let negative = RulingSegment {
            x0: -0.0,
            y0: -0.0,
            x1: 10.0,
            y1: -0.0,
        };
        let positive = RulingSegment {
            x0: 0.0,
            y0: 0.0,
            x1: 10.0,
            y1: 0.0,
        };
        assert!(RulingKey::from(&negative) == RulingKey::from(&positive));
    }

    #[test]
    fn ruled_exclusion_uses_cell_bboxes_not_outer_bbox() -> Result<(), DocsightError> {
        let table = InferredTable {
            page: 1,
            bbox: Rect::new(0.0, 0.0, 100.0, 100.0)?,
            rows: 2,
            columns: 2,
            header_rows: 0,
            cells: vec![
                InferredTableCell {
                    row: 0,
                    column: 0,
                    row_span: 1,
                    column_span: 1,
                    bbox: Some(Rect::new(0.0, 0.0, 40.0, 40.0)?),
                    text: "A".to_owned(),
                },
                InferredTableCell {
                    row: 1,
                    column: 1,
                    row_span: 1,
                    column_span: 1,
                    bbox: Some(Rect::new(60.0, 60.0, 100.0, 100.0)?),
                    text: "B".to_owned(),
                },
            ],
            confidence: 0.99,
            detector: TableDetectorKind::Ruled,
        };
        assert!(span_in_table_cells(20.0, 20.0, &table));
        assert!(span_in_table_cells(80.0, 80.0, &table));
        assert!(!span_in_table_cells(80.0, 20.0, &table));
        Ok(())
    }

    #[test]
    fn alignment_rejects_equal_count_rows_with_misaligned_edges() -> Result<(), DocsightError> {
        let spans = vec![
            TextSpanItem {
                text: "One".into(),
                bbox: Rect::new(10.0, 10.0, 40.0, 22.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "Two".into(),
                bbox: Rect::new(120.0, 10.0, 150.0, 22.0)?,
                font_size: 10.0,
                bold: true,
            },
            TextSpanItem {
                text: "ShiftedA".into(),
                bbox: Rect::new(60.0, 30.0, 95.0, 42.0)?,
                font_size: 10.0,
                bold: false,
            },
            TextSpanItem {
                text: "ShiftedB".into(),
                bbox: Rect::new(180.0, 30.0, 215.0, 42.0)?,
                font_size: 10.0,
                bold: false,
            },
        ];
        assert!(alignment::detect(1, &spans)?.is_empty());
        Ok(())
    }

    #[test]
    fn exporters_escape_and_guard_spans_and_headers() -> Result<(), DocsightError> {
        let cell = |row, column, row_span, column_span, text: &str| TableCell {
            id: ObjectId::new("cell", "digest", &format!("r{row}c{column}"))
                .unwrap_or(ObjectId::EMPTY),
            row,
            column,
            row_span,
            column_span,
            bbox: None,
            page: None,
            continuations: Vec::new(),
            format: Default::default(),
            text: text.to_owned(),
            blocks: Vec::new(),
            source: SourceSpan::new(format!("r{row}c{column}")),
        };
        let csv_table = TableBlock {
            rows: 1,
            columns: 2,
            header_rows: 0,
            cells: vec![cell(0, 0, 1, 1, "a\rb"), cell(0, 1, 1, 1, "plain")],
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        };
        assert_eq!(table_to_csv(&csv_table)?, "\"a\rb\",plain\n");

        let html_table = TableBlock {
            rows: 2,
            columns: 2,
            header_rows: 1,
            cells: vec![
                cell(0, 0, 1, 2, "O'Brien"),
                cell(0, 1, 1, 1, "Covered"),
                cell(1, 0, 1, 1, "L"),
                cell(1, 1, 1, 1, "R"),
            ],
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        };
        let html = table_to_html(&html_table)?;
        assert!(html.contains("O&#39;Brien"));
        assert!(html.contains("colspan=\"2\""));
        assert!(!html.contains("Covered"));

        let overflow_table = TableBlock {
            rows: 2,
            columns: 2,
            header_rows: 0,
            cells: vec![cell(0, 0, u32::MAX, 2, "bad")],
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        };
        assert!(matches!(
            table_to_html(&overflow_table),
            Err(DocsightError::ResourceLimit { .. })
        ));

        let no_header = TableBlock {
            rows: 2,
            columns: 2,
            header_rows: 0,
            cells: vec![
                cell(0, 0, 1, 1, "a\r\nb"),
                cell(0, 1, 1, 1, "x|y"),
                cell(1, 0, 1, 1, "c"),
                cell(1, 1, 1, 1, "d"),
            ],
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        };
        let md_no_header = table_to_markdown(&no_header)?;
        let no_header_lines: Vec<&str> = md_no_header.lines().collect();
        assert_eq!(no_header_lines.len(), 4);
        assert!(no_header_lines[0].trim_matches(['|', ' ']).is_empty());
        assert!(no_header_lines[1].contains("---"));
        assert!(no_header_lines[2].contains("a b"));
        assert!(no_header_lines[2].contains("x\\|y"));

        let two_headers = TableBlock {
            rows: 3,
            columns: 2,
            header_rows: 2,
            cells: vec![
                cell(0, 0, 1, 1, "H1"),
                cell(0, 1, 1, 1, "H2"),
                cell(1, 0, 1, 1, "S1"),
                cell(1, 1, 1, 1, "S2"),
                cell(2, 0, 1, 1, "V1"),
                cell(2, 1, 1, 1, "V2"),
            ],
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        };
        let md_two = table_to_markdown(&two_headers)?;
        let two_lines: Vec<&str> = md_two.lines().collect();
        assert_eq!(two_lines.len(), 4);
        assert!(two_lines[0].contains("H1"));
        assert!(two_lines[1].contains("S1"));
        assert!(two_lines[2].contains("---"));
        assert!(two_lines[3].contains("V1"));
        Ok(())
    }

    #[test]
    fn streaming_table_exporters_and_canonical_json_match_contract()
    -> Result<(), Box<dyn std::error::Error>> {
        let cell = |row, column, row_span, column_span, text: &str| TableCell {
            id: ObjectId::from_raw(format!("c_{row}_{column}")).unwrap_or(ObjectId::EMPTY),
            row,
            column,
            row_span,
            column_span,
            bbox: None,
            page: None,
            continuations: Vec::new(),
            format: Default::default(),
            text: text.to_owned(),
            blocks: Vec::new(),
            source: SourceSpan::new(format!("r{row}c{column}")),
        };
        let wide_text = "w".repeat(80);
        let table = TableBlock {
            rows: 3,
            columns: 3,
            header_rows: 1,
            cells: vec![
                cell(0, 0, 1, 2, "H1|\"a,b\""),
                cell(0, 2, 1, 1, "café"),
                cell(1, 0, 2, 1, &wide_text),
                cell(1, 1, 1, 1, "x\ty\r\nz"),
                cell(1, 2, 1, 1, "<tag>&'q'"),
                cell(2, 1, 1, 1, ""),
                cell(2, 2, 1, 1, "line1\nline2"),
            ],
            column_widths_pt: Some(vec![100.0, 80.0, 60.0]),
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: Some("structural".to_owned()),
        };

        let mut md = String::new();
        write_table_markdown(&table, &mut md)?;
        assert_eq!(md, table_to_markdown(&table)?);
        assert!(md.contains("(merged r0c0)"));
        assert!(md.contains("(merged r1c0)"));
        assert!(md.contains("H1\\|\"a,b\""));
        assert!(md.contains("x\ty z"));

        let mut csv = String::new();
        write_table_csv(&table, &mut csv)?;
        assert_eq!(csv, table_to_csv(&table)?);
        assert!(csv.contains("\"H1|\"\"a,b\"\"\""));
        assert!(csv.contains("\"line1\nline2\""));

        let mut tsv = String::new();
        write_table_tsv(&table, &mut tsv)?;
        assert_eq!(tsv, table_to_tsv(&table)?);
        assert!(tsv.contains("x y\r z"));
        assert!(tsv.contains("line1 line2"));

        let mut html = String::new();
        write_table_html(&table, &mut html)?;
        assert_eq!(html, table_to_html(&table)?);
        assert!(html.contains("&lt;tag&gt;&amp;&#39;q&#39;"));
        assert!(html.contains("rowspan=\"2\""));
        assert!(html.contains("colspan=\"2\""));

        let plain_json = table_to_json(&table, false)?;
        assert_eq!(plain_json, serde_json::to_value(&table)?);
        let mut raw_plain = Vec::new();
        write_table_json(&table, false, &mut raw_plain)?;
        assert_eq!(raw_plain, serde_json::to_vec(&table)?);

        let semantic_json = table_to_json(&table, true)?;
        assert_eq!(semantic_json["geometry_status"], "semantic_only");
        let mut raw_semantic = Vec::new();
        write_table_json(&table, true, &mut raw_semantic)?;
        let expected_semantic = format!(
            "{},\"geometry_status\":\"semantic_only\"}}",
            std::str::from_utf8(&raw_plain)?
                .strip_suffix('}')
                .ok_or("missing closing brace")?
        );
        assert_eq!(std::str::from_utf8(&raw_semantic)?, expected_semantic);

        assert!(table_has_non_whitespace_text(&table));
        let empty = TableBlock {
            rows: 1,
            columns: 1,
            header_rows: 0,
            cells: vec![cell(0, 0, 1, 1, " \t\n ")],
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        };
        assert!(!table_has_non_whitespace_text(&empty));
        let empty_json = table_to_json(&empty, false)?;
        assert!(empty_json.get("column_widths_pt").is_none());
        assert!(empty_json.get("detector").is_none());
        assert!(empty_json.get("geometry_status").is_none());
        Ok(())
    }

    #[test]
    fn sweep_line_handles_many_rulings_and_spans() -> Result<(), DocsightError> {
        let mut rulings = Vec::with_capacity(10_000);
        let mut spans = Vec::with_capacity(5_000);
        for idx in 0..2_500_u32 {
            let y = idx as f32 * 40.0;
            rulings.push(RulingSegment {
                x0: 10.0,
                y0: y,
                x1: 110.0,
                y1: y,
            });
            rulings.push(RulingSegment {
                x0: 10.0,
                y0: y + 18.0,
                x1: 110.0,
                y1: y + 18.0,
            });
            rulings.push(RulingSegment {
                x0: 10.0,
                y0: y,
                x1: 10.0,
                y1: y + 18.0,
            });
            rulings.push(RulingSegment {
                x0: 110.0,
                y0: y,
                x1: 110.0,
                y1: y + 18.0,
            });
            spans.push(TextSpanItem {
                text: format!("L{idx}"),
                bbox: Rect::new(15.0, y + 2.0, 50.0, y + 14.0)?,
                font_size: 10.0,
                bold: false,
            });
            spans.push(TextSpanItem {
                text: format!("R{idx}"),
                bbox: Rect::new(60.0, y + 2.0, 95.0, y + 14.0)?,
                font_size: 10.0,
                bold: false,
            });
        }
        let components = segment_rulings(&rulings);
        assert_eq!(components.len(), 2_500);
        let index = SpanRowIndex::new(&spans);
        let mut candidates = Vec::new();
        index.fill_candidates(400.0, 420.0, &mut candidates);
        assert_eq!(candidates.len(), 2);
        Ok(())
    }

    #[test]
    fn sparse_extreme_dimensions_export_without_hanging() -> Result<(), DocsightError> {
        let sparse = TableBlock {
            rows: u32::MAX,
            columns: 1,
            header_rows: 0,
            cells: vec![TableCell {
                id: ObjectId::from_raw("c_0_0").unwrap_or(ObjectId::EMPTY),
                row: 0,
                column: 0,
                row_span: 1,
                column_span: 1,
                bbox: None,
                page: None,
                continuations: Vec::new(),
                format: Default::default(),
                text: "Only".to_owned(),
                blocks: Vec::new(),
                source: SourceSpan::new("r0c0"),
            }],
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        };
        assert!(matches!(
            table_to_csv(&sparse),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            table_to_tsv(&sparse),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            table_to_markdown(&sparse),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            table_to_html(&sparse),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert_eq!(table_to_tsv_string(&sparse), "Only");

        let mut hostile_span = sparse.clone();
        hostile_span.cells[0].row_span = u32::MAX;
        assert!(matches!(
            table_to_csv(&hostile_span),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            table_to_tsv(&hostile_span),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            table_to_markdown(&hostile_span),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            table_to_html(&hostile_span),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert_eq!(table_to_tsv_string(&hostile_span), "Only");

        let mut duplicate_bomb = sparse;
        duplicate_bomb.rows = 1_000_000;
        let prototype = duplicate_bomb.cells[0].clone();
        duplicate_bomb.cells = vec![prototype; 4_000];
        assert!(matches!(
            table_to_csv(&duplicate_bomb),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            table_to_html(&duplicate_bomb),
            Err(DocsightError::MalformedDocument { .. })
        ));
        Ok(())
    }

    #[test]
    fn large_backed_table_passes_export_dimension_check() -> Result<(), DocsightError> {
        let side = 513_u32;
        let total = (side * side) as usize;
        assert!(total > MAX_INFERRED_TABLE_CELLS);
        let mut cells = Vec::with_capacity(total - 1);
        for row in 0..side {
            for col in 0..side {
                if row == side - 1 && col == side - 1 {
                    continue;
                }
                cells.push(TableCell {
                    id: ObjectId::EMPTY,
                    row,
                    column: col,
                    row_span: 1,
                    column_span: 1,
                    bbox: None,
                    page: None,
                    continuations: Vec::new(),
                    format: Default::default(),
                    text: String::new(),
                    blocks: Vec::new(),
                    source: SourceSpan::new("c"),
                });
            }
        }
        let table = TableBlock {
            rows: side,
            columns: side,
            header_rows: 0,
            cells,
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        };
        let sorted = sorted_in_bounds_cells(&table);
        assert_eq!(
            checked_table_export_dimensions(&table, &sorted)?,
            (side as usize, side as usize)
        );
        Ok(())
    }

    #[test]
    fn sparse_exporters_preserve_empty_rows_columns_and_covered_cells() -> Result<(), DocsightError>
    {
        let make_cell = |row, column, row_span, column_span, text: &str| TableCell {
            id: ObjectId::from_raw(format!("c_{row}_{column}")).unwrap_or(ObjectId::EMPTY),
            row,
            column,
            row_span,
            column_span,
            bbox: None,
            page: None,
            continuations: Vec::new(),
            format: Default::default(),
            text: text.to_owned(),
            blocks: Vec::new(),
            source: SourceSpan::new(format!("r{row}c{column}")),
        };

        let trailing_cols = TableBlock {
            rows: 1,
            columns: 3,
            header_rows: 0,
            cells: vec![make_cell(0, 0, 1, 1, "Only")],
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        };
        assert_eq!(table_to_csv(&trailing_cols)?, "Only,,\n");
        assert_eq!(table_to_tsv(&trailing_cols)?, "Only\t\t\n");

        let span_only_row = TableBlock {
            rows: 2,
            columns: 2,
            header_rows: 1,
            cells: vec![make_cell(0, 0, 2, 1, "Top"), make_cell(0, 1, 1, 1, "Right")],
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        };
        let md = table_to_markdown(&span_only_row)?;
        let md_lines: Vec<&str> = md.lines().collect();
        assert_eq!(md_lines.len(), 3);
        assert!(md_lines[2].contains("(merged r0c0)"));
        assert_eq!(
            table_to_html(&span_only_row)?,
            "<table>\n  <tr>\n    <th rowspan=\"2\">Top</th>\n    <th>Right</th>\n  </tr>\n  <tr>\n  </tr>\n</table>\n"
        );
        assert_eq!(table_to_csv(&span_only_row)?, "Top,Right\n,\n");
        assert_eq!(table_to_tsv(&span_only_row)?, "Top\tRight\n\t\n");
        assert_eq!(table_to_tsv_string(&span_only_row), "Top\tRight\n");

        let covered_empty = TableBlock {
            rows: 2,
            columns: 2,
            header_rows: 1,
            cells: vec![
                make_cell(0, 0, 2, 2, "Span"),
                make_cell(0, 1, 1, 1, ""),
                make_cell(1, 0, 1, 1, ""),
                make_cell(1, 1, 1, 1, ""),
            ],
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        };
        let covered_md = table_to_markdown(&covered_empty)?;
        assert_eq!(covered_md.matches("(merged r0c0)").count(), 3);
        Ok(())
    }
}
