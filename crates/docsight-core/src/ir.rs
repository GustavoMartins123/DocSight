use crate::hash::FxHashMap;
use crate::{Diagnostic, DocsightError, DocumentFormat, ObjectId, Rect};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const IR_SCHEMA_VERSION: &str = "1.6";
pub const IR_ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct IrVersion {
    pub schema_version: String,
    pub engine_version: String,
}

impl IrVersion {
    pub fn current() -> Self {
        Self {
            schema_version: IR_SCHEMA_VERSION.to_owned(),
            engine_version: IR_ENGINE_VERSION.to_owned(),
        }
    }

    pub fn is_current_schema(&self) -> bool {
        self.schema_version == IR_SCHEMA_VERSION
    }
}

impl Default for IrVersion {
    fn default() -> Self {
        Self::current()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceSpan {
    pub path: String,
    pub offset: Option<u64>,
    pub length: Option<u64>,
}

impl SourceSpan {
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            offset: None,
            length: None,
        }
    }

    pub fn with_range(path: impl Into<String>, offset: u64, length: u64) -> Self {
        Self {
            path: path.into(),
            offset: Some(offset),
            length: Some(length),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    Paragraph,
    Heading,
    ListItem,
    Table,
    Figure,
    Shape,
    Note,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParagraphBlock {
    pub text: String,
    pub style_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HeadingBlock {
    pub level: u8,
    pub text: String,
    pub style_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListItemBlock {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numbering_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_format: Option<RunFormat>,
    pub level: u8,
    pub marker: Option<String>,
    pub format: Option<String>,
    pub pattern: Option<String>,
    pub ordered: Option<bool>,
    pub text: String,
    pub style_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableCell {
    pub id: ObjectId,
    pub row: u32,
    pub column: u32,
    pub row_span: u32,
    pub column_span: u32,
    pub bbox: Option<Rect>,
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub continuations: Vec<BlockContinuation>,
    #[serde(default)]
    pub format: CellFormat,
    pub text: String,
    pub blocks: Vec<Block>,
    pub source: SourceSpan,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CellBorder {
    pub width_pt: f32,
    pub color_argb: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerticalAlignment {
    Top,
    Center,
    Bottom,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CellFormat {
    pub padding_pt: [f32; 4],
    pub fill_argb: Option<u32>,
    pub borders: [Option<CellBorder>; 4],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vertical_alignment: Option<VerticalAlignment>,
}

impl Default for CellFormat {
    fn default() -> Self {
        Self {
            padding_pt: [0.0, 5.4, 0.0, 5.4],
            fill_argb: None,
            borders: [None; 4],
            vertical_alignment: None,
        }
    }
}

impl TableCell {
    pub fn text_on_page(
        &self,
        page: u32,
        table_page: Option<u32>,
    ) -> Result<Option<String>, DocsightError> {
        let Some(first) = self.page.or(table_page) else {
            return Ok(None);
        };
        let length = self.text.chars().count();
        let (start, end) = if first == page {
            (
                0,
                self.continuations
                    .first()
                    .map_or(length, |fragment| fragment.text_start_char),
            )
        } else {
            let Some(index) = self
                .continuations
                .iter()
                .position(|fragment| fragment.page == page)
            else {
                return Ok(None);
            };
            (
                self.continuations[index].text_start_char,
                self.continuations
                    .get(index + 1)
                    .map_or(length, |fragment| fragment.text_start_char),
            )
        };
        if start > end || end > length {
            return Err(DocsightError::MalformedDocument {
                message: format!(
                    "cell {} has an invalid continuation range {start}..{end} for {length} characters on page {page}",
                    self.id
                ),
            });
        }
        Ok(Some(
            self.text.chars().skip(start).take(end - start).collect(),
        ))
    }
    pub fn nested_tables(&self) -> impl Iterator<Item = (&Block, &TableBlock)> {
        self.blocks.iter().filter_map(|block| match &block.content {
            BlockContent::Table(table) => Some((block, table)),
            _ => None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RowHeight {
    pub height_pt: f32,
    pub exact: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableBlock {
    pub rows: u32,
    pub columns: u32,
    pub header_rows: u32,
    pub cells: Vec<TableCell>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column_widths_pt: Option<Vec<f32>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_heights_pt: Vec<Option<RowHeight>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cant_split_rows: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detector: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FloatingWrap {
    None,
    Square,
    Tight,
    Through,
    TopAndBottom,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FloatingAnchor {
    pub offset_x_pt: f32,
    pub offset_y_pt: f32,
    pub wrap: FloatingWrap,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub horizontal_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vertical_from: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FigureBlock {
    pub alt_text: Option<String>,
    pub caption: Option<String>,
    pub resource_id: Option<String>,
    pub width_pt: Option<f32>,
    pub height_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floating: Option<FloatingAnchor>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ShapeBlock {
    pub shape_type: String,
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_argb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stroke_argb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stroke_width_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corner_radius_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floating: Option<FloatingAnchor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<Block>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteKind {
    Footnote,
    Endnote,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NoteBlock {
    pub kind: NoteKind,
    pub note_id: String,
    pub text: String,
    #[serde(default)]
    pub anchor_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnknownBlock {
    pub raw_tag: String,
    pub details: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BlockContent {
    Paragraph(ParagraphBlock),
    Heading(HeadingBlock),
    ListItem(ListItemBlock),
    Table(TableBlock),
    Figure(FigureBlock),
    Shape(ShapeBlock),
    Note(NoteBlock),
    Unknown(UnknownBlock),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextAlignment {
    Left,
    Center,
    Right,
    Justify,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabAlignment {
    Left,
    Center,
    Right,
    Decimal,
    Clear,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TabStop {
    pub position_pt: f32,
    pub alignment: TabAlignment,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leader: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ParagraphFormat {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contextual_spacing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_height_pt: Option<f32>,
    #[serde(default)]
    pub exact_line_height: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alignment: Option<TextAlignment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_before_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_after_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_spacing: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indent_left_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indent_right_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indent_first_line_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borders: Option<[Option<CellBorder>; 4]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tab_stops: Vec<TabStop>,
}

impl ParagraphFormat {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LayoutFlags {
    #[serde(default)]
    pub page_break_before: bool,
    #[serde(default)]
    pub break_after: bool,
    #[serde(default)]
    pub keep_with_next: bool,
    #[serde(default)]
    pub keep_lines: bool,
    #[serde(default)]
    pub widow_control: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlockContinuation {
    pub page: u32,
    pub bbox: Rect,
    pub text_start_char: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Block {
    pub id: ObjectId,
    pub kind: BlockKind,
    pub page: Option<u32>,
    pub bbox: Option<Rect>,
    pub z_index: i32,
    pub reading_order: u32,
    pub source: SourceSpan,
    pub confidence: f32,
    #[serde(default)]
    pub flags: LayoutFlags,
    #[serde(default, skip_serializing_if = "ParagraphFormat::is_default")]
    pub format: ParagraphFormat,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub continuations: Vec<BlockContinuation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inline_runs: Vec<InlineRun>,
    pub content: BlockContent,
}

impl Block {
    pub fn to_ref(&self) -> Option<BlockRef> {
        let page = self.page?;
        let bbox_pt = self.bbox?;
        Some(BlockRef {
            id: self.id,
            kind: self.kind,
            page,
            bbox_pt,
            z_index: self.z_index,
            reading_order: self.reading_order,
            source: self.source.clone(),
            confidence: self.confidence,
        })
    }

    pub fn fragments(&self) -> impl Iterator<Item = (u32, Rect)> + '_ {
        let primary = self.page.zip(self.bbox);
        primary.into_iter().chain(
            self.continuations
                .iter()
                .map(|continuation| (continuation.page, continuation.bbox)),
        )
    }

    pub fn occupies_page(&self, page: u32) -> bool {
        self.fragments().any(|(number, _)| number == page)
    }

    pub fn bbox_on_page(&self, page: u32) -> Option<Rect> {
        self.fragments()
            .find(|(number, _)| *number == page)
            .map(|(_, bbox)| bbox)
    }

    pub fn fragment_at_char(&self, char_index: usize) -> Option<(u32, Rect)> {
        let primary = self.page.zip(self.bbox)?;
        Some(
            self.continuations
                .iter()
                .take_while(|continuation| continuation.text_start_char <= char_index)
                .last()
                .map(|continuation| (continuation.page, continuation.bbox))
                .unwrap_or(primary),
        )
    }

    pub fn text_on_page(&self, page: u32) -> Result<Option<String>, DocsightError> {
        if let BlockContent::Table(table) = &self.content {
            if !self.occupies_page(page) {
                return Ok(None);
            }
            let mut rows = Vec::new();
            for row in 0..table.rows {
                let texts = table
                    .cells
                    .iter()
                    .filter(|cell| cell.row == row)
                    .map(|cell| cell.text_on_page(page, self.page))
                    .collect::<Result<Vec<_>, _>>()?
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>();
                if !texts.is_empty() {
                    rows.push(texts.join("\t"));
                }
            }
            return Ok(Some(rows.join("\n")));
        }
        if self.bbox_on_page(page).is_none() {
            return Ok(None);
        }

        let text = self.text();
        let text_len = text.chars().count();
        let (start, end) = if self.page == Some(page) {
            (
                0,
                self.continuations
                    .first()
                    .map_or(text_len, |continuation| continuation.text_start_char),
            )
        } else {
            let Some(index) = self
                .continuations
                .iter()
                .position(|continuation| continuation.page == page)
            else {
                return Ok(None);
            };
            (
                self.continuations[index].text_start_char,
                self.continuations
                    .get(index + 1)
                    .map_or(text_len, |continuation| continuation.text_start_char),
            )
        };

        if start > end || end > text_len {
            return Err(DocsightError::MalformedDocument {
                message: format!(
                    "block {} has an invalid text continuation range {start}..{end} on page {page} for {text_len} characters",
                    self.id
                ),
            });
        }

        Ok(Some(text.chars().skip(start).take(end - start).collect()))
    }

    pub fn text(&self) -> String {
        match &self.content {
            BlockContent::Paragraph(block) => block.text.clone(),
            BlockContent::Heading(block) => block.text.clone(),
            BlockContent::ListItem(block) => block.text.clone(),
            BlockContent::Table(block) => table_text(block),
            BlockContent::Figure(block) => block
                .caption
                .clone()
                .or_else(|| block.alt_text.clone())
                .unwrap_or_default(),
            BlockContent::Shape(block) => {
                if !block.blocks.is_empty() {
                    let text = block
                        .blocks
                        .iter()
                        .map(Block::text)
                        .filter(|value| !value.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !text.is_empty() {
                        return text;
                    }
                }
                block.label.clone().unwrap_or_default()
            }
            BlockContent::Note(block) => block.text.clone(),
            BlockContent::Unknown(block) => block.details.clone().unwrap_or_default(),
        }
    }

    pub fn visit_text(&self, mut visit: impl FnMut(&str)) {
        self.visit_text_dyn(&mut visit);
    }

    fn visit_text_dyn(&self, visit: &mut dyn FnMut(&str)) {
        match &self.content {
            BlockContent::Paragraph(block) => visit(&block.text),
            BlockContent::Heading(block) => visit(&block.text),
            BlockContent::ListItem(block) => visit(&block.text),
            BlockContent::Table(block) => visit_table_text(block, visit),
            BlockContent::Figure(block) => {
                if let Some(text) = block.caption.as_deref().or(block.alt_text.as_deref()) {
                    visit(text);
                }
            }
            BlockContent::Shape(block) => {
                if !block.blocks.is_empty() {
                    let mut wrote = false;
                    for child in &block.blocks {
                        let mut child_has_text = false;
                        child.visit_text_dyn(&mut |chunk| {
                            if !chunk.is_empty() {
                                if !child_has_text && wrote {
                                    visit("\n");
                                }
                                child_has_text = true;
                                wrote = true;
                                visit(chunk);
                            }
                        });
                    }
                    if wrote {
                        return;
                    }
                }
                if let Some(label) = block.label.as_deref() {
                    visit(label);
                }
            }
            BlockContent::Note(block) => visit(&block.text),
            BlockContent::Unknown(block) => {
                if let Some(details) = block.details.as_deref() {
                    visit(details);
                }
            }
        }
    }

    pub fn text_len_chars(&self) -> usize {
        match &self.content {
            BlockContent::Table(table) => table_text_len_chars(table),
            _ => {
                let mut total = 0_usize;
                self.visit_text(|chunk| {
                    total = total.saturating_add(chunk.chars().count());
                });
                total
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlockRef {
    pub id: ObjectId,
    pub kind: BlockKind,
    pub page: u32,
    pub bbox_pt: Rect,
    pub z_index: i32,
    pub reading_order: u32,
    pub source: SourceSpan,
    pub confidence: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageRef {
    pub number: u32,
    pub width_pt: f32,
    pub height_pt: f32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayKind {
    Header,
    Footer,
    Watermark,
    CommentMarker,
    Annotation,
}

fn is_zero_u16(value: &u16) -> bool {
    *value == 0
}

fn default_user_unit() -> f32 {
    1.0
}

fn is_default_user_unit(value: &f32) -> bool {
    *value == 1.0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Overlay {
    pub id: ObjectId,
    pub kind: OverlayKind,
    pub page: u32,
    pub bbox: Option<Rect>,
    pub text: String,
    pub source: SourceSpan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtype: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quad_points: Vec<[[f32; 2]; 4]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page {
    pub number: u32,
    pub width_pt: f32,
    pub height_pt: f32,
    #[serde(default, skip_serializing_if = "is_zero_u16")]
    pub rotation: u16,
    #[serde(
        default = "default_user_unit",
        skip_serializing_if = "is_default_user_unit"
    )]
    pub user_unit: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_index: Option<u32>,
    pub block_ids: Vec<ObjectId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub continued_block_ids: Vec<ObjectId>,
    pub overlays: Vec<Overlay>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SectionStart {
    #[default]
    NextPage,
    Continuous,
    EvenPage,
    OddPage,
    NextColumn,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeaderFooterKind {
    Header,
    Footer,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeaderFooterVariant {
    Default,
    First,
    Even,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HeaderWatermark {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation_deg: Option<f32>,
    pub subtype: String,
    pub confidence: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SectionHeaderFooter {
    pub kind: HeaderFooterKind,
    pub variant: HeaderFooterVariant,
    pub part: String,
    pub text: String,
    pub inherited: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<Block>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watermarks: Vec<HeaderWatermark>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Section {
    pub id: ObjectId,
    pub section_index: u32,
    pub page_width_pt: Option<f32>,
    pub page_height_pt: Option<f32>,
    pub margin_top_pt: Option<f32>,
    pub margin_right_pt: Option<f32>,
    pub margin_bottom_pt: Option<f32>,
    pub margin_left_pt: Option<f32>,
    pub header_text: Option<String>,
    pub footer_text: Option<String>,
    #[serde(default)]
    pub start: SectionStart,
    #[serde(default)]
    pub title_page: bool,
    #[serde(default)]
    pub even_and_odd_headers: bool,
    #[serde(default)]
    pub header_distance_pt: Option<f32>,
    #[serde(default)]
    pub footer_distance_pt: Option<f32>,
    #[serde(default = "default_section_columns")]
    pub columns: u32,
    #[serde(default)]
    pub column_spacing_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column_widths_pt: Option<Vec<f32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column_spacings_pt: Option<Vec<f32>>,
    #[serde(default)]
    pub gutter_pt: f32,
    #[serde(default)]
    pub page_number_start: Option<u32>,
    #[serde(default)]
    pub page_number_format: Option<String>,
    #[serde(default)]
    pub headers_footers: Vec<SectionHeaderFooter>,
    #[serde(default)]
    pub last_block_id: Option<ObjectId>,
}

fn default_section_columns() -> u32 {
    1
}

impl Section {
    pub fn header_footer(
        &self,
        kind: HeaderFooterKind,
        variant: HeaderFooterVariant,
    ) -> Option<&SectionHeaderFooter> {
        self.headers_footers
            .iter()
            .find(|entry| entry.kind == kind && entry.variant == variant)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Style {
    pub id: String,
    pub name: Option<String>,
    pub based_on: Option<String>,
    pub font_family: Option<String>,
    pub font_size_pt: Option<f32>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunFormat {
    pub font_family: Option<String>,
    pub font_size_pt: Option<f32>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub color_argb: Option<u32>,
    #[serde(default)]
    pub underline: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_family_ea: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_family_cs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_size_cs_pt: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bold_cs: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub italic_cs: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strike: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caps: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub small_caps: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vanish: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InlineRun {
    pub text: String,
    pub format: RunFormat,
    pub source: SourceSpan,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Font,
    Image,
    Relationship,
    EmbeddedObject,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Resource {
    pub id: ObjectId,
    pub kind: ResourceKind,
    pub name: String,
    pub target: String,
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_sha256: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DocumentMetadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub producer: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub custom_properties: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hyperlink {
    pub id: ObjectId,
    pub text: String,
    pub target: String,
    pub is_external: bool,
    pub page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bbox: Option<Rect>,
    #[serde(default)]
    pub anchor_path: Option<String>,
    pub source: SourceSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Comment {
    pub id: ObjectId,
    pub author: Option<String>,
    pub date: Option<String>,
    pub text: String,
    pub page: Option<u32>,
    #[serde(default)]
    pub anchor_path: Option<String>,
    pub source: SourceSpan,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackedChangeKind {
    Insert,
    Delete,
    MoveFrom,
    MoveTo,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TrackedChangeRecord {
    pub id: String,
    pub kind: TrackedChangeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<ObjectId>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TrackedChanges {
    pub insertions: usize,
    pub deletions: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub records: Vec<TrackedChangeRecord>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Bookmark {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<ObjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FontDeclaration {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panose1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pitch: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CustomXmlPart {
    pub path: String,
    pub sha256: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Structural,
    Inferred,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutlineItem {
    pub title: String,
    pub level: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<OutlineItem>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PageLabelEntry {
    pub page: u32,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StructureNode {
    pub role: String,
    pub origin: Origin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<StructureNode>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormFieldKind {
    Text,
    Checkbox,
    Radio,
    Choice,
    Signature,
    Pushbutton,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FormField {
    pub name: String,
    pub field_type: FormFieldKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bbox: Option<Rect>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct XmpMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub creators: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modify_date: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subjects: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AttachmentRecord {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub version: IrVersion,
    pub id: String,
    pub sha256: String,
    pub format: DocumentFormat,
    pub size_bytes: u64,
    pub metadata: DocumentMetadata,
    pub styles: Vec<Style>,
    pub sections: Vec<Section>,
    pub pages: Vec<Page>,
    pub blocks: Vec<Block>,
    pub resources: Vec<Resource>,
    pub links: Vec<Hyperlink>,
    pub comments: Vec<Comment>,
    pub tracked_changes: TrackedChanges,
    pub warnings: Vec<Diagnostic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outlines: Vec<OutlineItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub page_labels: Vec<PageLabelEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub structure_tree: Vec<StructureNode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub form_fields: Vec<FormField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xmp_metadata: Option<XmpMetadata>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bookmarks: Vec<Bookmark>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub font_table: Vec<FontDeclaration>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_xml_parts: Vec<CustomXmlPart>,
}

impl Document {
    pub fn paragraphs(&self) -> impl Iterator<Item = (&Block, &ParagraphBlock)> {
        self.blocks.iter().filter_map(|block| match &block.content {
            BlockContent::Paragraph(p) => Some((block, p)),
            _ => None,
        })
    }

    pub fn headings(&self) -> impl Iterator<Item = (&Block, &HeadingBlock)> {
        self.blocks.iter().filter_map(|block| match &block.content {
            BlockContent::Heading(h) => Some((block, h)),
            _ => None,
        })
    }

    pub fn list_items(&self) -> impl Iterator<Item = (&Block, &ListItemBlock)> {
        self.blocks.iter().filter_map(|block| match &block.content {
            BlockContent::ListItem(li) => Some((block, li)),
            _ => None,
        })
    }

    pub fn tables(&self) -> impl Iterator<Item = (&Block, &TableBlock)> {
        self.blocks.iter().filter_map(|block| match &block.content {
            BlockContent::Table(t) => Some((block, t)),
            _ => None,
        })
    }

    pub fn figures(&self) -> impl Iterator<Item = (&Block, &FigureBlock)> {
        self.blocks.iter().filter_map(|block| match &block.content {
            BlockContent::Figure(f) => Some((block, f)),
            _ => None,
        })
    }

    pub fn notes(&self) -> impl Iterator<Item = (&Block, &NoteBlock)> {
        self.blocks.iter().filter_map(|block| match &block.content {
            BlockContent::Note(n) => Some((block, n)),
            _ => None,
        })
    }

    pub fn find_table(&self, id: &str) -> Option<(&Block, &TableBlock)> {
        self.tables().find(|(block, _)| block.id.as_str() == id)
    }

    pub fn find_block(&self, id: &str) -> Option<&Block> {
        self.blocks.iter().find(|block| block.id.as_str() == id)
    }

    pub fn page(&self, number: u32) -> Option<&Page> {
        self.pages.iter().find(|page| page.number == number)
    }

    pub fn page_blocks(&self, number: u32) -> impl Iterator<Item = &Block> {
        self.blocks
            .iter()
            .filter(move |block| block.page == Some(number))
    }

    pub fn blocks_on_page(&self, number: u32) -> impl Iterator<Item = &Block> {
        self.blocks
            .iter()
            .filter(move |block| block.occupies_page(number))
    }

    pub fn section_block_ranges(&self) -> Result<Vec<std::ops::Range<usize>>, DocsightError> {
        if self.sections.is_empty() {
            return Err(DocsightError::MalformedDocument {
                message: "DOCX layout requires at least one section".to_owned(),
            });
        }
        let positions: FxHashMap<ObjectId, usize> = self
            .blocks
            .iter()
            .enumerate()
            .map(|(index, block)| (block.id, index))
            .collect();
        let last_section = self.sections.len() - 1;
        let mut ranges = Vec::with_capacity(self.sections.len());
        let mut start = 0_usize;
        for (position, section) in self.sections.iter().enumerate() {
            let declared_end = match &section.last_block_id {
                Some(id) => positions
                    .get(id)
                    .map(|index| index + 1)
                    .filter(|end| *end > start)
                    .ok_or_else(|| DocsightError::MalformedDocument {
                        message: format!(
                            "DOCX section {} ends at block {id}, which is not after the previous section",
                            section.section_index
                        ),
                    })?,
                None => start,
            };
            let end = if position == last_section {
                self.blocks.len()
            } else {
                declared_end
            };
            ranges.push(start..end);
            start = end;
        }
        Ok(ranges)
    }

    pub fn section_page_numbers(&self, section_index: u32) -> Result<BTreeSet<u32>, DocsightError> {
        let ranges = self.section_block_ranges()?;
        let mut pages: BTreeSet<u32> = self
            .section_pages(section_index)
            .map(|page| page.number)
            .collect();
        for (section, range) in self.sections.iter().zip(ranges) {
            if section.section_index != section_index {
                continue;
            }
            for block in &self.blocks[range] {
                pages.extend(block.fragments().map(|(page, _)| page));
            }
        }
        Ok(pages)
    }

    pub fn section_for_block(&self, id: &ObjectId) -> Result<Option<&Section>, DocsightError> {
        let Some(position) = self.blocks.iter().position(|block| block.id == *id) else {
            return Ok(None);
        };
        let ranges = self.section_block_ranges()?;
        Ok(self
            .sections
            .iter()
            .zip(ranges)
            .find(|(_, range)| range.contains(&position))
            .map(|(section, _)| section))
    }

    pub fn section_pages(&self, section_index: u32) -> impl Iterator<Item = &Page> {
        self.pages
            .iter()
            .filter(move |page| page.section_index == Some(section_index))
    }
}

fn table_text(table: &TableBlock) -> String {
    let rows = table.rows as usize;
    let mut grid = vec![Vec::new(); rows];
    for cell in &table.cells {
        if let Some(row) = grid.get_mut(cell.row as usize) {
            row.push(cell.text.clone());
        }
    }
    grid.into_iter()
        .map(|row| row.join("\t"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn visit_table_text(table: &TableBlock, visit: &mut (impl FnMut(&str) + ?Sized)) {
    let rows = table.rows;
    if rows == 0 {
        return;
    }
    let mut previous_row: Option<u32> = None;
    let mut non_decreasing = true;
    for cell in &table.cells {
        if cell.row >= rows {
            continue;
        }
        if let Some(prev) = previous_row
            && cell.row < prev
        {
            non_decreasing = false;
            break;
        }
        previous_row = Some(cell.row);
    }
    if non_decreasing {
        let mut current_row = 0_u32;
        let mut emitted_in_row = false;
        for cell in &table.cells {
            if cell.row >= rows {
                continue;
            }
            while current_row < cell.row {
                visit("\n");
                current_row += 1;
                emitted_in_row = false;
            }
            if emitted_in_row {
                visit("\t");
            }
            visit(&cell.text);
            emitted_in_row = true;
        }
        while current_row + 1 < rows {
            visit("\n");
            current_row += 1;
        }
        return;
    }
    let mut grid: FxHashMap<u32, Vec<&str>> = FxHashMap::default();
    for cell in &table.cells {
        if cell.row < rows {
            grid.entry(cell.row).or_default().push(&cell.text);
        }
    }
    for row in 0..rows {
        if row > 0 {
            visit("\n");
        }
        if let Some(cells) = grid.get(&row) {
            for (index, text) in cells.iter().enumerate() {
                if index > 0 {
                    visit("\t");
                }
                visit(text);
            }
        }
    }
}

fn table_text_len_chars(table: &TableBlock) -> usize {
    let rows = table.rows;
    if rows == 0 {
        return 0;
    }
    let mut total = usize::try_from(rows.saturating_sub(1)).unwrap_or(usize::MAX);
    let mut cells_per_row: FxHashMap<u32, usize> = FxHashMap::default();
    for cell in &table.cells {
        if cell.row >= rows {
            continue;
        }
        total = total.saturating_add(cell.text.chars().count());
        let count = cells_per_row.entry(cell.row).or_insert(0);
        if *count > 0 {
            total = total.saturating_add(1);
        }
        *count = count.saturating_add(1);
    }
    total
}

#[cfg(test)]
mod text_helper_tests {
    use super::*;

    fn make_block(content: BlockContent) -> Result<Block, DocsightError> {
        Ok(Block {
            id: ObjectId::from_raw("b_1")?,
            kind: BlockKind::Paragraph,
            page: None,
            bbox: None,
            z_index: 0,
            reading_order: 0,
            source: SourceSpan::new("test"),
            confidence: 1.0,
            flags: LayoutFlags::default(),
            format: ParagraphFormat::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content,
        })
    }

    fn collect_visited(block: &Block) -> String {
        let mut out = String::new();
        block.visit_text(|chunk| out.push_str(chunk));
        out
    }

    #[test]
    fn text_helpers_match_block_text_across_all_variants() -> Result<(), DocsightError> {
        let variants = [
            BlockContent::Paragraph(ParagraphBlock {
                text: "héllo world".to_owned(),
                style_id: None,
            }),
            BlockContent::Heading(HeadingBlock {
                level: 1,
                text: "Title".to_owned(),
                style_id: None,
            }),
            BlockContent::ListItem(ListItemBlock {
                numbering_id: None,
                marker_format: None,
                level: 0,
                marker: Some("1.".to_owned()),
                format: None,
                pattern: None,
                ordered: Some(true),
                text: "Item αβγ".to_owned(),
                style_id: None,
            }),
            BlockContent::Table(TableBlock {
                rows: 3,
                columns: 2,
                header_rows: 0,
                cells: vec![
                    TableCell {
                        id: ObjectId::from_raw("c_1")?,
                        row: 2,
                        column: 0,
                        row_span: 1,
                        column_span: 1,
                        bbox: None,
                        page: None,
                        continuations: Vec::new(),
                        format: CellFormat::default(),
                        text: "last".to_owned(),
                        blocks: Vec::new(),
                        source: SourceSpan::new("c1"),
                    },
                    TableCell {
                        id: ObjectId::from_raw("c_2")?,
                        row: 0,
                        column: 0,
                        row_span: 1,
                        column_span: 1,
                        bbox: None,
                        page: None,
                        continuations: Vec::new(),
                        format: CellFormat::default(),
                        text: "a".to_owned(),
                        blocks: Vec::new(),
                        source: SourceSpan::new("c2"),
                    },
                    TableCell {
                        id: ObjectId::from_raw("c_3")?,
                        row: 0,
                        column: 1,
                        row_span: 1,
                        column_span: 1,
                        bbox: None,
                        page: None,
                        continuations: Vec::new(),
                        format: CellFormat::default(),
                        text: "bc".to_owned(),
                        blocks: Vec::new(),
                        source: SourceSpan::new("c3"),
                    },
                ],
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            }),
            BlockContent::Table(TableBlock {
                rows: 2,
                columns: 2,
                header_rows: 0,
                cells: vec![
                    TableCell {
                        id: ObjectId::from_raw("c_4")?,
                        row: 0,
                        column: 0,
                        row_span: 1,
                        column_span: 1,
                        bbox: None,
                        page: None,
                        continuations: Vec::new(),
                        format: CellFormat::default(),
                        text: "ordered".to_owned(),
                        blocks: Vec::new(),
                        source: SourceSpan::new("c4"),
                    },
                    TableCell {
                        id: ObjectId::from_raw("c_5")?,
                        row: 1,
                        column: 0,
                        row_span: 1,
                        column_span: 1,
                        bbox: None,
                        page: None,
                        continuations: Vec::new(),
                        format: CellFormat::default(),
                        text: "row2".to_owned(),
                        blocks: Vec::new(),
                        source: SourceSpan::new("c5"),
                    },
                ],
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            }),
            BlockContent::Figure(FigureBlock {
                alt_text: Some("alt".to_owned()),
                caption: Some("caption".to_owned()),
                resource_id: None,
                width_pt: None,
                height_pt: None,
                floating: None,
            }),
            BlockContent::Figure(FigureBlock {
                alt_text: Some("alt only".to_owned()),
                caption: None,
                resource_id: None,
                width_pt: None,
                height_pt: None,
                floating: None,
            }),
            BlockContent::Shape(ShapeBlock {
                shape_type: "rect".to_owned(),
                label: Some("box".to_owned()),
                ..Default::default()
            }),
            BlockContent::Note(NoteBlock {
                kind: NoteKind::Footnote,
                note_id: "1".to_owned(),
                text: "note text".to_owned(),
                anchor_path: None,
            }),
            BlockContent::Unknown(UnknownBlock {
                raw_tag: "x:y".to_owned(),
                details: Some("opaque".to_owned()),
            }),
            BlockContent::Unknown(UnknownBlock {
                raw_tag: "x:z".to_owned(),
                details: None,
            }),
        ];
        for content in variants {
            let block = make_block(content)?;
            let expected = block.text();
            assert_eq!(collect_visited(&block), expected);
            assert_eq!(block.text_len_chars(), expected.chars().count());
        }
        Ok(())
    }
}
