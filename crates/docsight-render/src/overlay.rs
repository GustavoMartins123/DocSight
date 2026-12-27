use docsight_core::{Block, BlockContent, BlockKind, Document, OverlayKind, Rect};

const CHANNELS: usize = 3;
const GLYPH_WIDTH: i32 = 5;
const GLYPH_HEIGHT: i32 = 7;
const GLYPH_ADVANCE: i32 = 6;
const LABEL_PAD_X: i32 = 2;
const LABEL_PAD_Y: i32 = 1;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RenderFormat {
    #[default]
    Png,
    Svg,
}

impl RenderFormat {
    pub fn media_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Svg => "image/svg+xml",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RenderOverlayOptions {
    pub debug_boxes: bool,
    pub labels: bool,
}

impl RenderOverlayOptions {
    pub fn validate(self) -> Result<(), docsight_core::DocsightError> {
        if self.labels && !self.debug_boxes {
            return Err(docsight_core::DocsightError::InvalidArgument {
                message: "--labels requires --debug-boxes".to_owned(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DebugBox {
    pub id: String,
    pub kind_label: &'static str,
    pub rect: Rect,
    pub color: [u8; 3],
    pub draw_label: bool,
}

impl DebugBox {
    pub fn color_hex(&self) -> String {
        format!(
            "#{:02x}{:02x}{:02x}",
            self.color[0], self.color[1], self.color[2]
        )
    }

    pub fn text_color_rgb(&self) -> [u8; 3] {
        let luma = u32::from(self.color[0]) * 299
            + u32::from(self.color[1]) * 587
            + u32::from(self.color[2]) * 114;
        if luma >= 140_000 {
            [0, 0, 0]
        } else {
            [255, 255, 255]
        }
    }
}

fn color_for_block(kind: BlockKind) -> ([u8; 3], &'static str) {
    match kind {
        BlockKind::Heading => ([0x1D, 0x4E, 0xD8], "heading"),
        BlockKind::Paragraph => ([0x0F, 0x76, 0x6E], "paragraph"),
        BlockKind::ListItem => ([0x4D, 0x7C, 0x0F], "list_item"),
        BlockKind::Table => ([0xB4, 0x53, 0x09], "table"),
        BlockKind::Figure => ([0x7E, 0x22, 0xCE], "figure"),
        BlockKind::Shape => ([0xBE, 0x18, 0x5D], "shape"),
        BlockKind::Note => ([0x93, 0x33, 0xEA], "note"),
        BlockKind::Unknown => ([0x47, 0x55, 0x69], "unknown"),
    }
}

fn color_for_overlay(kind: OverlayKind) -> ([u8; 3], &'static str) {
    match kind {
        OverlayKind::Header => ([0x03, 0x69, 0xA1], "header"),
        OverlayKind::Footer => ([0x03, 0x69, 0xA1], "footer"),
        OverlayKind::Watermark => ([0x64, 0x74, 0x8B], "watermark"),
        OverlayKind::CommentMarker => ([0xDC, 0x26, 0x26], "comment_marker"),
        OverlayKind::Annotation => ([0xCA, 0x8A, 0x04], "annotation"),
    }
}

fn collect_block_boxes(block: &Block, page_number: u32, out: &mut Vec<DebugBox>) {
    if let Some(rect) = block.bbox_on_page(page_number) {
        let (color, kind_label) = color_for_block(block.kind);
        out.push(DebugBox {
            id: block.id.as_str().to_owned(),
            kind_label,
            rect,
            color,
            draw_label: true,
        });
    }
    if let BlockContent::Table(table) = &block.content {
        for cell in &table.cells {
            let cell_rect = if cell.page.or(block.page) == Some(page_number) {
                cell.bbox
            } else {
                cell.continuations
                    .iter()
                    .find(|fragment| fragment.page == page_number)
                    .map(|fragment| fragment.bbox)
            };
            if let Some(rect) = cell_rect {
                out.push(DebugBox {
                    id: cell.id.as_str().to_owned(),
                    kind_label: "table_cell",
                    rect,
                    color: [0xD9, 0x77, 0x06],
                    draw_label: false,
                });
            }
            for child in &cell.blocks {
                collect_block_boxes(child, page_number, out);
            }
        }
    }
}

pub fn collect_page_debug_boxes(document: &Document, page_number: u32) -> Vec<DebugBox> {
    let mut boxes = Vec::new();
    for block in &document.blocks {
        collect_block_boxes(block, page_number, &mut boxes);
    }
    if let Some(page) = document.page(page_number) {
        for overlay in &page.overlays {
            if let Some(rect) = overlay.bbox {
                let (color, kind_label) = color_for_overlay(overlay.kind);
                boxes.push(DebugBox {
                    id: overlay.id.as_str().to_owned(),
                    kind_label,
                    rect,
                    color,
                    draw_label: true,
                });
            }
        }
    }
    for link in &document.links {
        if link.page == Some(page_number)
            && let Some(rect) = link.bbox
        {
            boxes.push(DebugBox {
                id: link.id.as_str().to_owned(),
                kind_label: "hyperlink",
                rect,
                color: [0x25, 0x63, 0xEB],
                draw_label: true,
            });
        }
    }
    boxes
}

#[allow(clippy::too_many_arguments)]
pub fn draw_debug_overlays_on_band(
    pixels: &mut [u8],
    width_px: u32,
    height_px: u32,
    band_y0: u32,
    band_h: u32,
    target_bbox: Rect,
    dpi: u16,
    boxes: &[DebugBox],
    labels: bool,
) {
    if boxes.is_empty() || width_px == 0 || height_px == 0 || band_h == 0 {
        return;
    }
    let scale = f32::from(dpi) / 72.0;
    let band_y1 = band_y0.saturating_add(band_h).min(height_px);
    let max_x = width_px as i32;
    let max_y = band_y1 as i32;
    let min_y = band_y0 as i32;

    for debug_box in boxes {
        let Some((x0, y0, x1, y1)) = project_rect_to_pixels(debug_box.rect, target_bbox, scale)
        else {
            continue;
        };
        if x1 < 0 || x0 >= max_x || y1 < min_y || y0 >= max_y {
            continue;
        }
        draw_rect_outline_in_band(
            pixels,
            width_px,
            band_y0,
            band_h,
            x0,
            y0,
            x1,
            y1,
            debug_box.color,
        );
    }

    if labels {
        for debug_box in boxes {
            if !debug_box.draw_label || debug_box.id.is_empty() {
                continue;
            }
            let Some((x0, y0, x1, y1)) = project_rect_to_pixels(debug_box.rect, target_bbox, scale)
            else {
                continue;
            };
            if x1 < 0 || x0 >= max_x || y1 < min_y || y0 >= max_y {
                continue;
            }
            draw_label_in_band(
                pixels,
                width_px,
                height_px,
                band_y0,
                band_h,
                x0,
                y0,
                &debug_box.id,
                debug_box.color,
                debug_box.text_color_rgb(),
            );
        }
    }
}

fn project_rect_to_pixels(rect: Rect, target: Rect, scale: f32) -> Option<(i32, i32, i32, i32)> {
    let x0_f = ((rect.x0 - target.x0) * scale).floor();
    let y0_f = ((rect.y0 - target.y0) * scale).floor();
    let x1_f = ((rect.x1 - target.x0) * scale).ceil() - 1.0;
    let y1_f = ((rect.y1 - target.y0) * scale).ceil() - 1.0;
    if !x0_f.is_finite() || !y0_f.is_finite() || !x1_f.is_finite() || !y1_f.is_finite() {
        return None;
    }
    let min_i = i32::MIN as f32 + 64.0;
    let max_i = i32::MAX as f32 - 64.0;
    let x0 = x0_f.clamp(min_i, max_i) as i32;
    let y0 = y0_f.clamp(min_i, max_i) as i32;
    let x1 = x1_f.clamp(min_i, max_i).max(x0 as f32) as i32;
    let y1 = y1_f.clamp(min_i, max_i).max(y0 as f32) as i32;
    Some((x0, y0, x1, y1))
}

#[allow(clippy::too_many_arguments)]
fn draw_rect_outline_in_band(
    pixels: &mut [u8],
    width_px: u32,
    band_y0: u32,
    band_h: u32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: [u8; 3],
) {
    let width_i = width_px as i32;
    let band_start = band_y0 as i32;
    let band_end = band_start.saturating_add(band_h as i32);
    let draw_x0 = x0.max(0);
    let draw_x1 = x1.min(width_i - 1);
    if draw_x0 > draw_x1 {
        return;
    }
    if y0 >= band_start && y0 < band_end {
        for x in draw_x0..=draw_x1 {
            set_pixel(pixels, width_px, x, y0 - band_start, color);
        }
    }
    if y1 != y0 && y1 >= band_start && y1 < band_end {
        for x in draw_x0..=draw_x1 {
            set_pixel(pixels, width_px, x, y1 - band_start, color);
        }
    }
    let vert_y0 = y0.max(band_start);
    let vert_y1 = y1.min(band_end - 1);
    if x0 >= 0 && x0 < width_i {
        for y in vert_y0..=vert_y1 {
            set_pixel(pixels, width_px, x0, y - band_start, color);
        }
    }
    if x1 != x0 && x1 >= 0 && x1 < width_i {
        for y in vert_y0..=vert_y1 {
            set_pixel(pixels, width_px, x1, y - band_start, color);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_label_in_band(
    pixels: &mut [u8],
    width_px: u32,
    height_px: u32,
    band_y0: u32,
    band_h: u32,
    anchor_x: i32,
    anchor_y: i32,
    text: &str,
    bg: [u8; 3],
    fg: [u8; 3],
) {
    let char_count = text.chars().count();
    let tag_w = (char_count as i32)
        .saturating_mul(GLYPH_ADVANCE)
        .saturating_sub(1)
        .saturating_add(LABEL_PAD_X * 2);
    let tag_h = GLYPH_HEIGHT + LABEL_PAD_Y * 2;
    let max_x = width_px as i32;
    let max_y = height_px as i32;
    let tag_x0 = anchor_x.clamp(0, max_x.saturating_sub(1));
    let tag_y0 = anchor_y.clamp(0, max_y.saturating_sub(tag_h).max(0));
    let tag_x1 = tag_x0.saturating_add(tag_w).min(max_x);
    let tag_y1 = tag_y0.saturating_add(tag_h).min(max_y);

    let band_start = band_y0 as i32;
    let band_end = band_start.saturating_add(band_h as i32);
    if tag_y1 <= band_start || tag_y0 >= band_end || tag_x1 <= tag_x0 {
        return;
    }
    let clip_y0 = tag_y0.max(band_start);
    let clip_y1 = tag_y1.min(band_end);
    for y in clip_y0..clip_y1 {
        let local_y = y - band_start;
        for x in tag_x0..tag_x1 {
            set_pixel(pixels, width_px, x, local_y, bg);
        }
    }
    let mut cursor_x = tag_x0 + LABEL_PAD_X;
    let text_y0 = tag_y0 + LABEL_PAD_Y;
    for ch in text.chars() {
        if cursor_x >= tag_x1 {
            break;
        }
        let glyph = ascii_glyph_5x7(ch);
        for (row, bits) in glyph.iter().enumerate() {
            let y = text_y0 + row as i32;
            if y < clip_y0 || y >= clip_y1 {
                continue;
            }
            let local_y = y - band_start;
            for col in 0..GLYPH_WIDTH {
                let x = cursor_x + col;
                if x >= tag_x1 {
                    break;
                }
                if ((bits >> (GLYPH_WIDTH - 1 - col)) & 1) != 0 {
                    set_pixel(pixels, width_px, x, local_y, fg);
                }
            }
        }
        cursor_x = cursor_x.saturating_add(GLYPH_ADVANCE);
    }
}

fn set_pixel(pixels: &mut [u8], width_px: u32, x: i32, local_y: i32, color: [u8; 3]) {
    if x < 0 || local_y < 0 {
        return;
    }
    let Some(offset) = usize::try_from(local_y)
        .ok()
        .and_then(|y| y.checked_mul(width_px as usize))
        .and_then(|row| row.checked_add(x as usize))
        .and_then(|idx| idx.checked_mul(CHANNELS))
    else {
        return;
    };
    if let Some(pixel) = pixels.get_mut(offset..offset + CHANNELS) {
        pixel[0] = color[0];
        pixel[1] = color[1];
        pixel[2] = color[2];
    }
}

fn ascii_glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_lowercase() {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'a' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'b' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'c' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'd' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'e' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'f' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'g' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0E],
        'h' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'i' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'j' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'k' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'l' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'm' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'n' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'o' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'p' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'r' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        's' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        't' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'u' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'v' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'w' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'x' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        _ => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_labels_without_debug_boxes() {
        let options = RenderOverlayOptions {
            debug_boxes: false,
            labels: true,
        };
        assert!(options.validate().is_err());
    }

    #[test]
    fn banded_overlay_draws_exact_border_and_labels_deterministically()
    -> Result<(), docsight_core::DocsightError> {
        let target = Rect::new(0.0, 0.0, 100.0, 100.0)?;
        let box_rect = Rect::new(10.0, 20.0, 60.0, 50.0)?;
        let boxes = vec![DebugBox {
            id: "p_abc".to_owned(),
            kind_label: "paragraph",
            rect: box_rect,
            color: [0x0F, 0x76, 0x6E],
            draw_label: true,
        }];
        let mut band_top = vec![255_u8; 100 * 30 * 3];
        let mut band_bottom = vec![255_u8; 100 * 70 * 3];
        draw_debug_overlays_on_band(&mut band_top, 100, 100, 0, 30, target, 72, &boxes, true);
        draw_debug_overlays_on_band(&mut band_bottom, 100, 100, 30, 70, target, 72, &boxes, true);

        let mut single = vec![255_u8; 100 * 100 * 3];
        draw_debug_overlays_on_band(&mut single, 100, 100, 0, 100, target, 72, &boxes, true);

        let mut stitched = band_top;
        stitched.extend_from_slice(&band_bottom);
        assert_eq!(stitched, single);

        let corner = (20 * 100 + 10) * 3;
        assert_eq!(&stitched[corner..corner + 3], &[0x0F, 0x76, 0x6E]);
        let outside = (5 * 100 + 5) * 3;
        assert_eq!(&stitched[outside..outside + 3], &[255, 255, 255]);
        Ok(())
    }
}
