use crate::{RenderMetadata, RenderOutputMode, RenderedImage};
use docsight_core::{ByteLru, DecodedImage, Diagnostic, DocsightError, PngStreamWriter, Rect};
use docsight_fonts::RasterFont;
use docsight_layout::{LaidOutPage, ShapeGeometryKind, ShapeLayout};
use std::collections::BTreeMap;
use std::io::Write;

const MIN_DPI: u16 = 36;
const TILE_SIZE: i32 = 256;
pub(crate) const DEFAULT_BAND_HEIGHT: u32 = 256;

#[derive(Clone, Copy)]
struct Color {
    red: u8,
    green: u8,
    blue: u8,
}

pub(crate) struct DocxBandRasterizer<'a> {
    page: &'a LaidOutPage,
    target: Rect,
    width: u32,
    height: u32,
    scale: f32,
    images: &'a ByteLru<String, DecodedImage>,
    bypassed_images: &'a BTreeMap<String, DecodedImage>,
    fonts: &'a docsight_fonts::FontBook,
    rasters: BTreeMap<String, RasterFont>,
    canvas: Canvas,
    max_raster_pixels: u64,
}

impl<'a> DocxBandRasterizer<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        page: &'a LaidOutPage,
        dpi: u16,
        crop: Option<Rect>,
        images: &'a ByteLru<String, DecodedImage>,
        bypassed_images: &'a BTreeMap<String, DecodedImage>,
        fonts: &'a docsight_fonts::FontBook,
        max_raster_pixels: u64,
        initial_band_height: u32,
    ) -> Result<Self, DocsightError> {
        if dpi < MIN_DPI {
            return Err(DocsightError::InvalidArgument {
                message: format!("DPI must be at least {MIN_DPI}"),
            });
        }
        if initial_band_height == 0 {
            return Err(DocsightError::InvalidArgument {
                message: "raster band height must be at least 1 row".to_owned(),
            });
        }
        let page_rect = Rect::new(0.0, 0.0, page.width_pt, page.height_pt)?;
        let target = match crop {
            Some(target) => {
                if target.x0 < page_rect.x0
                    || target.y0 < page_rect.y0
                    || target.x1 > page_rect.x1
                    || target.y1 > page_rect.y1
                {
                    return Err(DocsightError::InvalidArgument {
                        message: "crop rectangle must be fully inside the DOCX page".to_owned(),
                    });
                }
                target
            }
            None => page_rect,
        };
        let scale = f32::from(dpi) / 72.0;
        let width_px = checked_dimension(target.width(), scale, "width")?;
        let height_px = checked_dimension(target.height(), scale, "height")?;
        let pixels = u64::from(width_px)
            .checked_mul(u64::from(height_px))
            .ok_or_else(|| raster_limit_with(max_raster_pixels))?;
        if pixels > max_raster_pixels {
            return Err(raster_limit_with(max_raster_pixels));
        }
        let alloc_band_h = initial_band_height.min(height_px);
        let band_bytes = usize::try_from(width_px)
            .ok()
            .and_then(|w| w.checked_mul(alloc_band_h as usize))
            .and_then(|count| count.checked_mul(3))
            .ok_or_else(|| raster_limit_with(max_raster_pixels))?;
        let mut band_pixels = Vec::new();
        band_pixels
            .try_reserve_exact(band_bytes)
            .map_err(|_| raster_limit_with(max_raster_pixels))?;
        band_pixels.resize(band_bytes, 255);
        Ok(Self {
            page,
            target,
            width: width_px,
            height: height_px,
            scale,
            images,
            bypassed_images,
            fonts,
            rasters: BTreeMap::new(),
            canvas: Canvas {
                width: width_px,
                band_y0: 0,
                band_h: alloc_band_h,
                pixels: band_pixels,
                scale,
                offset_x: target.x0,
                offset_y: target.y0,
            },
            max_raster_pixels,
        })
    }

    pub(crate) fn target(&self) -> Rect {
        self.target
    }

    pub(crate) fn width(&self) -> u32 {
        self.width
    }

    pub(crate) fn height(&self) -> u32 {
        self.height
    }

    pub(crate) fn render_band(&mut self, y0: u32, band_h: u32) -> Result<&[u8], DocsightError> {
        if y0 >= self.height || band_h == 0 {
            return Err(DocsightError::InvalidArgument {
                message: "raster band falls outside image height".to_owned(),
            });
        }
        let active_h = band_h.min(self.height - y0);
        let byte_len = usize::try_from(self.width)
            .ok()
            .and_then(|w| w.checked_mul(active_h as usize))
            .and_then(|count| count.checked_mul(3))
            .ok_or_else(|| raster_limit_with(self.max_raster_pixels))?;
        if self.canvas.pixels.len() < byte_len {
            let extra = byte_len.saturating_sub(self.canvas.pixels.len());
            self.canvas
                .pixels
                .try_reserve_exact(extra)
                .map_err(|_| raster_limit_with(self.max_raster_pixels))?;
            self.canvas.pixels.resize(byte_len, 255);
        }
        self.canvas.pixels[..byte_len].fill(255);
        self.canvas.band_y0 =
            i32::try_from(y0).map_err(|_| raster_limit_with(self.max_raster_pixels))?;
        self.canvas.band_h = active_h;

        for fill in &self.page.fills {
            if !self.canvas.rect_visible(fill.rect) {
                continue;
            }
            let color = Color {
                red: ((fill.color_argb >> 16) & 255) as u8,
                green: ((fill.color_argb >> 8) & 255) as u8,
                blue: (fill.color_argb & 255) as u8,
            };
            self.canvas.fill_rect(
                fill.rect.x0,
                fill.rect.y0,
                fill.rect.x1,
                fill.rect.y1,
                color,
            );
        }
        for image in &self.page.images {
            if !self.canvas.rect_visible(image.rect) {
                continue;
            }
            let decoded = self
                .images
                .peek(&image.target)
                .or_else(|| self.bypassed_images.get(&image.target))
                .ok_or_else(|| DocsightError::BackendFailure {
                    backend: "docsight-render".to_owned(),
                    message: format!(
                        "validated image {} has no decoded pixel buffer",
                        image.target
                    ),
                })?;
            self.canvas.draw_image(image.rect, decoded);
        }
        for border in &self.page.borders {
            let padded_x0 = border.rect.x0 - 1.0;
            let padded_y0 = border.rect.y0 - 1.0;
            let padded_x1 = border.rect.x1 + 1.0;
            let padded_y1 = border.rect.y1 + 1.0;
            if !self
                .canvas
                .bounds_visible(padded_x0, padded_y0, padded_x1, padded_y1)
            {
                continue;
            }
            let color = Color {
                red: ((border.color_argb >> 16) & 0xff) as u8,
                green: ((border.color_argb >> 8) & 0xff) as u8,
                blue: (border.color_argb & 0xff) as u8,
            };
            self.canvas.stroke_rect(border.rect, color);
        }
        for shape in &self.page.shapes {
            let pad = (shape.stroke_width_pt * 0.5).max(1.0);
            let (bx0, by0, bx1, by1) = match shape.line_points {
                Some((x0, y0, x1, y1)) => (
                    x0.min(x1) - pad,
                    y0.min(y1) - pad,
                    x0.max(x1) + pad,
                    y0.max(y1) + pad,
                ),
                None => (
                    shape.rect.x0 - pad,
                    shape.rect.y0 - pad,
                    shape.rect.x1 + pad,
                    shape.rect.y1 + pad,
                ),
            };
            if !self.canvas.bounds_visible(bx0, by0, bx1, by1) {
                continue;
            }
            self.canvas.draw_shape(shape);
        }
        for run in &self.page.runs {
            let pad = run.font_size.max(0.0);
            if !self.canvas.bounds_visible(
                run.bbox.x0 - pad,
                run.bbox.y0 - pad,
                run.bbox.x1 + pad,
                run.bbox.y1 + pad,
            ) {
                continue;
            }
            let color = Color {
                red: ((run.color_argb >> 16) & 255) as u8,
                green: ((run.color_argb >> 8) & 255) as u8,
                blue: (run.color_argb & 255) as u8,
            };
            if let Some(bg) = run.highlight_argb {
                let bg_color = Color {
                    red: ((bg >> 16) & 255) as u8,
                    green: ((bg >> 8) & 255) as u8,
                    blue: (bg & 255) as u8,
                };
                self.canvas
                    .fill_rect(run.bbox.x0, run.bbox.y0, run.bbox.x1, run.bbox.y1, bg_color);
            }
            if let Some(line) = run.underline {
                self.canvas
                    .fill_rect(line.x0, line.y0, line.x1, line.y1, color);
            }
            let face = self.fonts.resolve(&run.font_family, run.bold, run.italic)?;
            if !self.rasters.contains_key(&face.sha256) {
                self.rasters.insert(face.sha256.clone(), face.rasterizer()?);
            }
            let raster =
                self.rasters
                    .get(&face.sha256)
                    .ok_or_else(|| DocsightError::BackendFailure {
                        backend: "docsight-fonts".to_owned(),
                        message: "resolved font has no rasterizer".to_owned(),
                    })?;
            let shaped = if run.rtl {
                face.shape_cached_with_direction(&run.text, run.font_size, true)?
            } else {
                face.shape_cached(&run.text, run.font_size)?
            };
            let baseline = run.baseline;
            for glyph in shaped.glyphs.iter() {
                let bitmap = raster.rasterize_cached(glyph.id, run.font_size * self.scale)?;
                let left = ((run.bbox.x0 + glyph.x - self.target.x0) * self.scale).round() as i32
                    + bitmap.left;
                let top = ((baseline - glyph.y - self.target.y0) * self.scale).round() as i32
                    - bitmap.bottom
                    - i32::try_from(bitmap.height)
                        .map_err(|_| raster_limit_with(self.max_raster_pixels))?;
                self.canvas.blit_alpha_bitmap(
                    left,
                    top,
                    bitmap.width,
                    bitmap.height,
                    &bitmap.coverage,
                    color,
                );
            }
            if let Some(line) = run.strike {
                self.canvas
                    .fill_rect(line.x0, line.y0, line.x1, line.y1, color);
            }
        }
        Ok(&self.canvas.pixels[..byte_len])
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rasterize_docx_page_to_writer<W: Write>(
    page: &LaidOutPage,
    dpi: u16,
    crop: Option<Rect>,
    warnings: Vec<Diagnostic>,
    images: &ByteLru<String, DecodedImage>,
    bypassed_images: &BTreeMap<String, DecodedImage>,
    fonts: &docsight_fonts::FontBook,
    max_raster_pixels: u64,
    writer: W,
) -> Result<(RenderMetadata, Vec<Diagnostic>, W), DocsightError> {
    let mut rasterizer = DocxBandRasterizer::new(
        page,
        dpi,
        crop,
        images,
        bypassed_images,
        fonts,
        max_raster_pixels,
        DEFAULT_BAND_HEIGHT,
    )?;
    let width_px = rasterizer.width();
    let height_px = rasterizer.height();
    let target = rasterizer.target();
    let row_bytes = usize::try_from(width_px)
        .ok()
        .and_then(|w| w.checked_mul(3))
        .ok_or_else(|| raster_limit_with(max_raster_pixels))?;
    let mut png_writer = PngStreamWriter::new_rgb(writer, width_px, height_px)?;
    let mut y0 = 0_u32;
    while y0 < height_px {
        let active_h = DEFAULT_BAND_HEIGHT.min(height_px - y0);
        let band = rasterizer.render_band(y0, active_h)?;
        for row in band.chunks_exact(row_bytes) {
            png_writer.write_row(row)?;
        }
        y0 += active_h;
    }
    let writer = png_writer.finish()?;
    Ok((
        RenderMetadata {
            page: page.number,
            dpi,
            bbox: target,
            width_px,
            height_px,
            media_type: "image/png",
        },
        warnings,
        writer,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rasterize_docx_page(
    page: &LaidOutPage,
    dpi: u16,
    crop: Option<Rect>,
    warnings: Vec<Diagnostic>,
    images: &ByteLru<String, DecodedImage>,
    bypassed_images: &BTreeMap<String, DecodedImage>,
    fonts: &docsight_fonts::FontBook,
    output_mode: RenderOutputMode,
    max_raster_pixels: u64,
) -> Result<RenderedImage, DocsightError> {
    let mut rasterizer = DocxBandRasterizer::new(
        page,
        dpi,
        crop,
        images,
        bypassed_images,
        fonts,
        max_raster_pixels,
        DEFAULT_BAND_HEIGHT,
    )?;
    let width_px = rasterizer.width();
    let height_px = rasterizer.height();
    let target = rasterizer.target();
    let row_bytes = usize::try_from(width_px)
        .ok()
        .and_then(|w| w.checked_mul(3))
        .ok_or_else(|| raster_limit_with(max_raster_pixels))?;
    let total_bytes = row_bytes
        .checked_mul(height_px as usize)
        .ok_or_else(|| raster_limit_with(max_raster_pixels))?;
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(total_bytes)
        .map_err(|_| raster_limit_with(max_raster_pixels))?;
    let mut png_writer = match output_mode {
        RenderOutputMode::PixelsOnly => None,
        RenderOutputMode::PngAndPixels => {
            Some(PngStreamWriter::new_rgb(Vec::new(), width_px, height_px)?)
        }
    };
    let mut y0 = 0_u32;
    while y0 < height_px {
        let active_h = DEFAULT_BAND_HEIGHT.min(height_px - y0);
        let band = rasterizer.render_band(y0, active_h)?;
        pixels.extend_from_slice(band);
        if let Some(writer) = png_writer.as_mut() {
            for row in band.chunks_exact(row_bytes) {
                writer.write_row(row)?;
            }
        }
        y0 += active_h;
    }
    let png = match png_writer {
        None => Vec::new(),
        Some(writer) => writer.finish()?,
    };

    Ok(RenderedImage {
        metadata: RenderMetadata {
            page: page.number,
            dpi,
            bbox: target,
            width_px,
            height_px,
            media_type: "image/png",
        },
        warnings,
        png,
        pixels,
    })
}

struct Canvas {
    width: u32,
    band_y0: i32,
    band_h: u32,
    pixels: Vec<u8>,
    scale: f32,
    offset_x: f32,
    offset_y: f32,
}

impl Canvas {
    fn band_y1(&self) -> i32 {
        self.band_y0.saturating_add(self.band_h as i32)
    }

    fn rect_visible(&self, rect: Rect) -> bool {
        self.bounds_visible(rect.x0, rect.y0, rect.x1, rect.y1)
    }

    fn bounds_visible(&self, x0: f32, y0: f32, x1: f32, y1: f32) -> bool {
        let px0 = ((x0 - self.offset_x) * self.scale).floor() as i32;
        let py0 = ((y0 - self.offset_y) * self.scale).floor() as i32;
        let px1 = ((x1 - self.offset_x) * self.scale).ceil() as i32;
        let py1 = ((y1 - self.offset_y) * self.scale).ceil() as i32;
        px1.min(self.width as i32) > px0.max(0) && py1.min(self.band_y1()) > py0.max(self.band_y0)
    }

    fn draw_image(&mut self, rect: Rect, image: &DecodedImage) {
        let left = ((rect.x0 - self.offset_x) * self.scale).round();
        let top = ((rect.y0 - self.offset_y) * self.scale).round();
        let right = ((rect.x1 - self.offset_x) * self.scale).round();
        let bottom = ((rect.y1 - self.offset_y) * self.scale).round();
        let target_width = (right - left).max(0.0) as u32;
        let target_height = (bottom - top).max(0.0) as u32;
        if target_width == 0 || target_height == 0 || image.width == 0 || image.height == 0 {
            return;
        }
        let scale_mode = match (
            target_width.cmp(&image.width),
            target_height.cmp(&image.height),
        ) {
            (std::cmp::Ordering::Equal, std::cmp::Ordering::Equal) => ImageScaleMode::Exact,
            (
                std::cmp::Ordering::Less | std::cmp::Ordering::Equal,
                std::cmp::Ordering::Less | std::cmp::Ordering::Equal,
            ) => ImageScaleMode::Downscale,
            (
                std::cmp::Ordering::Greater | std::cmp::Ordering::Equal,
                std::cmp::Ordering::Greater | std::cmp::Ordering::Equal,
            ) => ImageScaleMode::Upscale,
            (std::cmp::Ordering::Greater, std::cmp::Ordering::Less) => {
                ImageScaleMode::UpscaleXDownscaleY
            }
            (std::cmp::Ordering::Less, std::cmp::Ordering::Greater) => {
                ImageScaleMode::DownscaleXUpscaleY
            }
        };
        let top_i = top as i32;
        let left_i = left as i32;
        let y0 = top_i.max(self.band_y0);
        let x0 = left_i.max(0);
        let y1 = top_i
            .saturating_add(target_height as i32)
            .min(self.band_y1());
        let x1 = left_i
            .saturating_add(target_width as i32)
            .min(self.width as i32);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let canvas_w = self.width as usize;
        let mut tile_y0 = y0;
        while tile_y0 < y1 {
            let tile_y1 = (tile_y0 + TILE_SIZE).min(y1);
            let mut tile_x0 = x0;
            while tile_x0 < x1 {
                let tile_x1 = (tile_x0 + TILE_SIZE).min(x1);
                for device_y in tile_y0..tile_y1 {
                    let row = (device_y - top_i) as u32;
                    let row_base = (device_y - self.band_y0) as usize * canvas_w;
                    let (sy0, sy1, by0, by1, bwy) = match scale_mode {
                        ImageScaleMode::Exact => (row, row + 1, row, row, 0),
                        ImageScaleMode::Downscale | ImageScaleMode::UpscaleXDownscaleY => {
                            let sy0 =
                                u64::from(row) * u64::from(image.height) / u64::from(target_height);
                            let sy1 = (u64::from(row + 1) * u64::from(image.height))
                                .div_ceil(u64::from(target_height))
                                .max(sy0 + 1)
                                .min(u64::from(image.height));
                            (sy0 as u32, sy1 as u32, 0, 0, 0)
                        }
                        ImageScaleMode::Upscale | ImageScaleMode::DownscaleXUpscaleY => {
                            let (by0, by1, bwy) =
                                bilinear_axis_weights(row, target_height, image.height);
                            (0, 0, by0, by1, bwy)
                        }
                    };
                    for device_x in tile_x0..tile_x1 {
                        let column = (device_x - left_i) as u32;
                        let sample = match scale_mode {
                            ImageScaleMode::Exact => {
                                let Some(sample) = image.pixel(column, row) else {
                                    continue;
                                };
                                sample
                            }
                            ImageScaleMode::Downscale => {
                                let sx0 = u64::from(column) * u64::from(image.width)
                                    / u64::from(target_width);
                                let sx1 = (u64::from(column + 1) * u64::from(image.width))
                                    .div_ceil(u64::from(target_width))
                                    .max(sx0 + 1)
                                    .min(u64::from(image.width));
                                area_sample_rgba(
                                    image,
                                    column,
                                    row,
                                    target_width,
                                    target_height,
                                    sx0 as u32,
                                    sy0,
                                    sx1 as u32,
                                    sy1,
                                )
                            }
                            ImageScaleMode::Upscale => {
                                let (bx0, bx1, bwx) =
                                    bilinear_axis_weights(column, target_width, image.width);
                                bilinear_sample_rgba(image, bx0, bx1, bwx, by0, by1, bwy)
                            }
                            ImageScaleMode::UpscaleXDownscaleY => {
                                let (bx0, bx1, bwx) =
                                    bilinear_axis_weights(column, target_width, image.width);
                                upscale_x_downscale_y_rgba(
                                    image,
                                    bx0,
                                    bx1,
                                    bwx,
                                    row,
                                    target_height,
                                    sy0,
                                    sy1,
                                )
                            }
                            ImageScaleMode::DownscaleXUpscaleY => {
                                let sx0 = u64::from(column) * u64::from(image.width)
                                    / u64::from(target_width);
                                let sx1 = (u64::from(column + 1) * u64::from(image.width))
                                    .div_ceil(u64::from(target_width))
                                    .max(sx0 + 1)
                                    .min(u64::from(image.width));
                                downscale_x_upscale_y_rgba(
                                    image,
                                    column,
                                    target_width,
                                    sx0 as u32,
                                    sx1 as u32,
                                    by0,
                                    by1,
                                    bwy,
                                )
                            }
                        };
                        let alpha = u16::from(sample[3]);
                        if alpha == 0 {
                            continue;
                        }
                        let index = (row_base + device_x as usize) * 3;
                        if let Some(slot) = self.pixels.get_mut(index..index + 3) {
                            let inv = 255_u16 - alpha;
                            slot[0] = div_255_round(
                                u16::from(sample[0]) * alpha + u16::from(slot[0]) * inv,
                            );
                            slot[1] = div_255_round(
                                u16::from(sample[1]) * alpha + u16::from(slot[1]) * inv,
                            );
                            slot[2] = div_255_round(
                                u16::from(sample[2]) * alpha + u16::from(slot[2]) * inv,
                            );
                        }
                    }
                }
                tile_x0 = tile_x1;
            }
            tile_y0 = tile_y1;
        }
    }

    fn blend_pixel(&mut self, px: i32, py: i32, argb: u32) {
        if px < 0 || px >= self.width as i32 || py < self.band_y0 || py >= self.band_y1() {
            return;
        }
        let alpha = ((argb >> 24) & 0xff) as u16;
        if alpha == 0 {
            return;
        }
        let red = ((argb >> 16) & 0xff) as u16;
        let green = ((argb >> 8) & 0xff) as u16;
        let blue = (argb & 0xff) as u16;
        let index = ((py - self.band_y0) as usize * self.width as usize + px as usize) * 3;
        if let Some(slot) = self.pixels.get_mut(index..index + 3) {
            if alpha == 255 {
                slot[0] = red as u8;
                slot[1] = green as u8;
                slot[2] = blue as u8;
            } else {
                let inv = 255_u16 - alpha;
                slot[0] = div_255_round(red * alpha + u16::from(slot[0]) * inv);
                slot[1] = div_255_round(green * alpha + u16::from(slot[1]) * inv);
                slot[2] = div_255_round(blue * alpha + u16::from(slot[2]) * inv);
            }
        }
    }

    fn draw_shape(&mut self, shape: &ShapeLayout) {
        match shape.kind {
            ShapeGeometryKind::Line => self.draw_line_shape(shape),
            ShapeGeometryKind::Rect => self.draw_rect_shape(shape),
            ShapeGeometryKind::RoundRect => self.draw_round_rect_shape(shape),
            ShapeGeometryKind::Ellipse => self.draw_ellipse_shape(shape),
        }
    }

    fn draw_line_shape(&mut self, shape: &ShapeLayout) {
        let Some(stroke) = shape.stroke_argb else {
            return;
        };
        if shape.stroke_width_pt <= 0.0 {
            return;
        }
        let (x0, y0, x1, y1) = shape.line_points.unwrap_or((
            shape.rect.x0,
            shape.rect.y0,
            shape.rect.x1,
            shape.rect.y1,
        ));
        let ax = (x0 - self.offset_x) * self.scale;
        let ay = (y0 - self.offset_y) * self.scale;
        let bx = (x1 - self.offset_x) * self.scale;
        let by = (y1 - self.offset_y) * self.scale;
        let half_w = ((shape.stroke_width_pt * self.scale) * 0.5).max(0.5);
        let px0 = ((ax.min(bx) - half_w).floor() as i32).max(0);
        let py0 = ((ay.min(by) - half_w).floor() as i32).max(self.band_y0);
        let px1 = ((ax.max(bx) + half_w).ceil() as i32).min(self.width as i32);
        let py1 = ((ay.max(by) + half_w).ceil() as i32).min(self.band_y1());
        if px1 <= px0 || py1 <= py0 {
            return;
        }
        let dx = bx - ax;
        let dy = by - ay;
        let len_sq = dx * dx + dy * dy;
        let half_w_sq = half_w * half_w;
        for py in py0..py1 {
            let cy = py as f32 + 0.5;
            for px in px0..px1 {
                let cx = px as f32 + 0.5;
                let t = if len_sq > 1e-6 {
                    (((cx - ax) * dx + (cy - ay) * dy) / len_sq).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let proj_x = ax + t * dx;
                let proj_y = ay + t * dy;
                let dist_sq = (cx - proj_x) * (cx - proj_x) + (cy - proj_y) * (cy - proj_y);
                if dist_sq <= half_w_sq {
                    self.blend_pixel(px, py, stroke);
                }
            }
        }
    }

    fn draw_rect_shape(&mut self, shape: &ShapeLayout) {
        let rx0 = (shape.rect.x0 - self.offset_x) * self.scale;
        let ry0 = (shape.rect.y0 - self.offset_y) * self.scale;
        let rx1 = (shape.rect.x1 - self.offset_x) * self.scale;
        let ry1 = (shape.rect.y1 - self.offset_y) * self.scale;
        if let Some(fill) = shape.fill_argb {
            let px0 = (rx0.floor() as i32).max(0);
            let py0 = (ry0.floor() as i32).max(self.band_y0);
            let px1 = (rx1.ceil() as i32).min(self.width as i32);
            let py1 = (ry1.ceil() as i32).min(self.band_y1());
            for py in py0..py1 {
                let cy = py as f32 + 0.5;
                if cy < ry0 || cy > ry1 {
                    continue;
                }
                for px in px0..px1 {
                    let cx = px as f32 + 0.5;
                    if cx >= rx0 && cx <= rx1 {
                        self.blend_pixel(px, py, fill);
                    }
                }
            }
        }
        if let Some(stroke) = shape.stroke_argb
            && shape.stroke_width_pt > 0.0
        {
            let half = ((shape.stroke_width_pt * self.scale) * 0.5).max(0.5);
            let ox0 = rx0 - half;
            let oy0 = ry0 - half;
            let ox1 = rx1 + half;
            let oy1 = ry1 + half;
            let ix0 = rx0 + half;
            let iy0 = ry0 + half;
            let ix1 = rx1 - half;
            let iy1 = ry1 - half;
            let px0 = (ox0.floor() as i32).max(0);
            let py0 = (oy0.floor() as i32).max(self.band_y0);
            let px1 = (ox1.ceil() as i32).min(self.width as i32);
            let py1 = (oy1.ceil() as i32).min(self.band_y1());
            for py in py0..py1 {
                let cy = py as f32 + 0.5;
                if cy < oy0 || cy > oy1 {
                    continue;
                }
                for px in px0..px1 {
                    let cx = px as f32 + 0.5;
                    if cx < ox0 || cx > ox1 {
                        continue;
                    }
                    let inside_inner =
                        ix0 < ix1 && iy0 < iy1 && cx > ix0 && cx < ix1 && cy > iy0 && cy < iy1;
                    if !inside_inner {
                        self.blend_pixel(px, py, stroke);
                    }
                }
            }
        }
    }

    fn draw_round_rect_shape(&mut self, shape: &ShapeLayout) {
        let rx0 = (shape.rect.x0 - self.offset_x) * self.scale;
        let ry0 = (shape.rect.y0 - self.offset_y) * self.scale;
        let rx1 = (shape.rect.x1 - self.offset_x) * self.scale;
        let ry1 = (shape.rect.y1 - self.offset_y) * self.scale;
        let cx = (rx0 + rx1) * 0.5;
        let cy = (ry0 + ry1) * 0.5;
        let hx = (rx1 - rx0) * 0.5;
        let hy = (ry1 - ry0) * 0.5;
        if hx <= 0.0 || hy <= 0.0 {
            return;
        }
        let radius = (shape.corner_radius_pt * self.scale).clamp(0.0, hx.min(hy));
        if let Some(fill) = shape.fill_argb {
            let px0 = (rx0.floor() as i32).max(0);
            let py0 = (ry0.floor() as i32).max(self.band_y0);
            let px1 = (rx1.ceil() as i32).min(self.width as i32);
            let py1 = (ry1.ceil() as i32).min(self.band_y1());
            for py in py0..py1 {
                let y = py as f32 + 0.5;
                for px in px0..px1 {
                    let x = px as f32 + 0.5;
                    if sd_round_rect(x, y, cx, cy, hx, hy, radius) <= 0.0 {
                        self.blend_pixel(px, py, fill);
                    }
                }
            }
        }
        if let Some(stroke) = shape.stroke_argb
            && shape.stroke_width_pt > 0.0
        {
            let half = ((shape.stroke_width_pt * self.scale) * 0.5).max(0.5);
            let px0 = ((rx0 - half).floor() as i32).max(0);
            let py0 = ((ry0 - half).floor() as i32).max(self.band_y0);
            let px1 = ((rx1 + half).ceil() as i32).min(self.width as i32);
            let py1 = ((ry1 + half).ceil() as i32).min(self.band_y1());
            for py in py0..py1 {
                let y = py as f32 + 0.5;
                for px in px0..px1 {
                    let x = px as f32 + 0.5;
                    if sd_round_rect(x, y, cx, cy, hx, hy, radius).abs() <= half {
                        self.blend_pixel(px, py, stroke);
                    }
                }
            }
        }
    }

    fn draw_ellipse_shape(&mut self, shape: &ShapeLayout) {
        let rx0 = (shape.rect.x0 - self.offset_x) * self.scale;
        let ry0 = (shape.rect.y0 - self.offset_y) * self.scale;
        let rx1 = (shape.rect.x1 - self.offset_x) * self.scale;
        let ry1 = (shape.rect.y1 - self.offset_y) * self.scale;
        let cx = (rx0 + rx1) * 0.5;
        let cy = (ry0 + ry1) * 0.5;
        let rx = (rx1 - rx0) * 0.5;
        let ry = (ry1 - ry0) * 0.5;
        if rx <= 0.0 || ry <= 0.0 {
            return;
        }
        if let Some(fill) = shape.fill_argb {
            let px0 = (rx0.floor() as i32).max(0);
            let py0 = (ry0.floor() as i32).max(self.band_y0);
            let px1 = (rx1.ceil() as i32).min(self.width as i32);
            let py1 = (ry1.ceil() as i32).min(self.band_y1());
            for py in py0..py1 {
                let ny = (py as f32 + 0.5 - cy) / ry;
                let ny2 = ny * ny;
                if ny2 > 1.0 {
                    continue;
                }
                for px in px0..px1 {
                    let nx = (px as f32 + 0.5 - cx) / rx;
                    if nx * nx + ny2 <= 1.0 {
                        self.blend_pixel(px, py, fill);
                    }
                }
            }
        }
        if let Some(stroke) = shape.stroke_argb
            && shape.stroke_width_pt > 0.0
        {
            let half = ((shape.stroke_width_pt * self.scale) * 0.5).max(0.5);
            let orx = rx + half;
            let ory = ry + half;
            let irx = (rx - half).max(0.0);
            let iry = (ry - half).max(0.0);
            let px0 = ((rx0 - half).floor() as i32).max(0);
            let py0 = ((ry0 - half).floor() as i32).max(self.band_y0);
            let px1 = ((rx1 + half).ceil() as i32).min(self.width as i32);
            let py1 = ((ry1 + half).ceil() as i32).min(self.band_y1());
            for py in py0..py1 {
                let y = py as f32 + 0.5 - cy;
                let ony = y / ory;
                let ony2 = ony * ony;
                if ony2 > 1.0 {
                    continue;
                }
                for px in px0..px1 {
                    let x = px as f32 + 0.5 - cx;
                    let onx = x / orx;
                    if onx * onx + ony2 > 1.0 {
                        continue;
                    }
                    let inside_inner = if irx > 0.0 && iry > 0.0 {
                        let inx = x / irx;
                        let iny = y / iry;
                        inx * inx + iny * iny < 1.0
                    } else {
                        false
                    };
                    if !inside_inner {
                        self.blend_pixel(px, py, stroke);
                    }
                }
            }
        }
    }

    fn stroke_rect(&mut self, rect: Rect, color: Color) {
        self.fill_rect(rect.x0, rect.y0, rect.x1, rect.y0 + 1.0, color);
        self.fill_rect(rect.x0, rect.y1 - 1.0, rect.x1, rect.y1, color);
        self.fill_rect(rect.x0, rect.y0, rect.x0 + 1.0, rect.y1, color);
        self.fill_rect(rect.x1 - 1.0, rect.y0, rect.x1, rect.y1, color);
    }

    fn fill_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: Color) {
        let px0 = (((x0 - self.offset_x) * self.scale).floor() as i32).max(0);
        let py0 = (((y0 - self.offset_y) * self.scale).floor() as i32).max(self.band_y0);
        let px1 = (((x1 - self.offset_x) * self.scale).ceil() as i32).min(self.width as i32);
        let py1 = (((y1 - self.offset_y) * self.scale).ceil() as i32).min(self.band_y1());
        if px1 <= px0 || py1 <= py0 {
            return;
        }
        let span_bytes = (px1 - px0) as usize * 3;
        let canvas_w = self.width as usize;
        for y in py0..py1 {
            let start = ((y - self.band_y0) as usize * canvas_w + px0 as usize) * 3;
            let row = &mut self.pixels[start..start + span_bytes];
            for pixel in row.chunks_exact_mut(3) {
                pixel[0] = color.red;
                pixel[1] = color.green;
                pixel[2] = color.blue;
            }
        }
    }

    fn blit_alpha_bitmap(
        &mut self,
        left: i32,
        top: i32,
        bitmap_width: usize,
        bitmap_height: usize,
        coverage: &[u8],
        color: Color,
    ) {
        if bitmap_width == 0 || bitmap_height == 0 {
            return;
        }
        let x0 = left.max(0);
        let y0 = top.max(self.band_y0);
        let x1 = left
            .saturating_add(bitmap_width as i32)
            .min(self.width as i32);
        let y1 = top.saturating_add(bitmap_height as i32).min(self.band_y1());
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let skip_x = (x0 - left) as usize;
        let copy_w = (x1 - x0) as usize;
        let canvas_w = self.width as usize;
        for y in y0..y1 {
            let src_y = (y - top) as usize;
            let src_start = src_y * bitmap_width + skip_x;
            let dst_start = ((y - self.band_y0) as usize * canvas_w + x0 as usize) * 3;
            let mut offset = 0_usize;
            while offset < copy_w {
                let chunk = (copy_w - offset).min(TILE_SIZE as usize);
                blend_row_u8(
                    &mut self.pixels[dst_start + offset * 3..dst_start + (offset + chunk) * 3],
                    color,
                    &coverage[src_start + offset..src_start + offset + chunk],
                );
                offset += chunk;
            }
        }
    }
}

fn sd_round_rect(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, radius: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - radius);
    let qy = (py - cy).abs() - (hy - radius);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - radius
}

fn div_255_round(value: u16) -> u8 {
    let shifted = value.wrapping_add(128);
    (shifted.wrapping_add(shifted >> 8) >> 8) as u8
}

fn blend_row_u8(dst_rgb: &mut [u8], color: Color, alphas: &[u8]) {
    let red = u16::from(color.red);
    let green = u16::from(color.green);
    let blue = u16::from(color.blue);
    for (pixel, &alpha) in dst_rgb.chunks_exact_mut(3).zip(alphas.iter()) {
        let a = u16::from(alpha);
        let inv = 255_u16 - a;
        pixel[0] = div_255_round(red * a + u16::from(pixel[0]) * inv);
        pixel[1] = div_255_round(green * a + u16::from(pixel[1]) * inv);
        pixel[2] = div_255_round(blue * a + u16::from(pixel[2]) * inv);
    }
}

const BILINEAR_SCALE: u64 = 65_536;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ImageScaleMode {
    Exact,
    Downscale,
    Upscale,
    UpscaleXDownscaleY,
    DownscaleXUpscaleY,
}

fn bilinear_axis_weights(dst_coord: u32, dst_len: u32, src_len: u32) -> (u32, u32, u64) {
    if src_len <= 1 || dst_len == 0 {
        return (0, 0, 0);
    }
    let tw = u128::from(dst_len);
    let sw = u128::from(src_len);
    let pos2 = (2 * u128::from(dst_coord) + 1) * sw;
    if pos2 <= tw {
        return (0, 0, 0);
    }
    let max_pos2 = (2 * sw - 1) * tw;
    if pos2 >= max_pos2 {
        let last = src_len - 1;
        return (last, last, 0);
    }
    let shifted = pos2 - tw;
    let den = 2 * tw;
    let i0 = (shifted / den) as u32;
    let rem = shifted % den;
    let w1 = ((rem * u128::from(BILINEAR_SCALE) + tw) / den) as u64;
    if w1 == 0 {
        (i0, i0, 0)
    } else if w1 >= BILINEAR_SCALE {
        let next = i0 + 1;
        (next, next, 0)
    } else {
        (i0, i0 + 1, w1)
    }
}

fn finish_premultiplied_rgba(
    red_sum: u128,
    green_sum: u128,
    blue_sum: u128,
    alpha_sum: u128,
    total_weight: u128,
) -> [u8; 4] {
    if total_weight == 0 || alpha_sum == 0 {
        return [0, 0, 0, 0];
    }
    let alpha = ((alpha_sum + total_weight / 2) / total_weight) as u8;
    let half = alpha_sum / 2;
    [
        ((red_sum + half) / alpha_sum) as u8,
        ((green_sum + half) / alpha_sum) as u8,
        ((blue_sum + half) / alpha_sum) as u8,
        alpha,
    ]
}

fn bilinear_sample_rgba(
    image: &DecodedImage,
    x0: u32,
    x1: u32,
    wx: u64,
    y0: u32,
    y1: u32,
    wy: u64,
) -> [u8; 4] {
    if wx == 0 && wy == 0 {
        return image.pixel(x0, y0).unwrap_or([0, 0, 0, 0]);
    }
    let wx0 = u128::from(BILINEAR_SCALE - wx);
    let wx1 = u128::from(wx);
    let wy0 = u128::from(BILINEAR_SCALE - wy);
    let wy1 = u128::from(wy);
    let taps = [
        (x0, y0, wx0 * wy0),
        (x1, y0, wx1 * wy0),
        (x0, y1, wx0 * wy1),
        (x1, y1, wx1 * wy1),
    ];
    let mut red_sum = 0_u128;
    let mut green_sum = 0_u128;
    let mut blue_sum = 0_u128;
    let mut alpha_sum = 0_u128;
    let mut total_weight = 0_u128;
    for (sx, sy, weight) in taps {
        if weight == 0 {
            continue;
        }
        if let Some(sample) = image.pixel(sx, sy) {
            let a = weight * u128::from(sample[3]);
            red_sum += u128::from(sample[0]) * a;
            green_sum += u128::from(sample[1]) * a;
            blue_sum += u128::from(sample[2]) * a;
            alpha_sum += a;
            total_weight += weight;
        }
    }
    finish_premultiplied_rgba(red_sum, green_sum, blue_sum, alpha_sum, total_weight)
}

#[allow(clippy::too_many_arguments)]
fn upscale_x_downscale_y_rgba(
    image: &DecodedImage,
    x0: u32,
    x1: u32,
    wx: u64,
    dy: u32,
    target_height: u32,
    sy0: u32,
    sy1: u32,
) -> [u8; 4] {
    let th = u128::from(target_height);
    let sh = u128::from(image.height);
    let dst_y0 = u128::from(dy) * sh;
    let dst_y1 = dst_y0 + sh;
    let wx0 = u128::from(BILINEAR_SCALE - wx);
    let wx1 = u128::from(wx);
    let mut red_sum = 0_u128;
    let mut green_sum = 0_u128;
    let mut blue_sum = 0_u128;
    let mut alpha_sum = 0_u128;
    let mut total_weight = 0_u128;
    for sy in sy0..sy1 {
        let py0 = u128::from(sy) * th;
        let py1 = py0 + th;
        let wy = dst_y1.min(py1).saturating_sub(dst_y0.max(py0));
        if wy == 0 {
            continue;
        }
        for (sx, w_axis) in [(x0, wx0), (x1, wx1)] {
            if w_axis == 0 {
                continue;
            }
            if let Some(sample) = image.pixel(sx, sy) {
                let weight = w_axis * wy;
                let a = weight * u128::from(sample[3]);
                red_sum += u128::from(sample[0]) * a;
                green_sum += u128::from(sample[1]) * a;
                blue_sum += u128::from(sample[2]) * a;
                alpha_sum += a;
                total_weight += weight;
            }
        }
    }
    finish_premultiplied_rgba(red_sum, green_sum, blue_sum, alpha_sum, total_weight)
}

#[allow(clippy::too_many_arguments)]
fn downscale_x_upscale_y_rgba(
    image: &DecodedImage,
    dx: u32,
    target_width: u32,
    sx0: u32,
    sx1: u32,
    y0: u32,
    y1: u32,
    wy: u64,
) -> [u8; 4] {
    let tw = u128::from(target_width);
    let sw = u128::from(image.width);
    let dst_x0 = u128::from(dx) * sw;
    let dst_x1 = dst_x0 + sw;
    let wy0 = u128::from(BILINEAR_SCALE - wy);
    let wy1 = u128::from(wy);
    let mut red_sum = 0_u128;
    let mut green_sum = 0_u128;
    let mut blue_sum = 0_u128;
    let mut alpha_sum = 0_u128;
    let mut total_weight = 0_u128;
    for sx in sx0..sx1 {
        let px0 = u128::from(sx) * tw;
        let px1 = px0 + tw;
        let wx = dst_x1.min(px1).saturating_sub(dst_x0.max(px0));
        if wx == 0 {
            continue;
        }
        for (sy, w_axis) in [(y0, wy0), (y1, wy1)] {
            if w_axis == 0 {
                continue;
            }
            if let Some(sample) = image.pixel(sx, sy) {
                let weight = wx * w_axis;
                let a = weight * u128::from(sample[3]);
                red_sum += u128::from(sample[0]) * a;
                green_sum += u128::from(sample[1]) * a;
                blue_sum += u128::from(sample[2]) * a;
                alpha_sum += a;
                total_weight += weight;
            }
        }
    }
    finish_premultiplied_rgba(red_sum, green_sum, blue_sum, alpha_sum, total_weight)
}

#[allow(clippy::too_many_arguments)]
fn area_sample_rgba(
    image: &DecodedImage,
    dx: u32,
    dy: u32,
    target_width: u32,
    target_height: u32,
    sx0: u32,
    sy0: u32,
    sx1: u32,
    sy1: u32,
) -> [u8; 4] {
    let tw = u128::from(target_width);
    let th = u128::from(target_height);
    let sw = u128::from(image.width);
    let sh = u128::from(image.height);
    let dst_x0 = u128::from(dx) * sw;
    let dst_x1 = dst_x0 + sw;
    let dst_y0 = u128::from(dy) * sh;
    let dst_y1 = dst_y0 + sh;
    let mut red_sum = 0_u128;
    let mut green_sum = 0_u128;
    let mut blue_sum = 0_u128;
    let mut alpha_sum = 0_u128;
    let mut total_weight = 0_u128;
    for sy in sy0..sy1 {
        let py0 = u128::from(sy) * th;
        let py1 = py0 + th;
        let wy = dst_y1.min(py1).saturating_sub(dst_y0.max(py0));
        if wy == 0 {
            continue;
        }
        for sx in sx0..sx1 {
            let px0 = u128::from(sx) * tw;
            let px1 = px0 + tw;
            let wx = dst_x1.min(px1).saturating_sub(dst_x0.max(px0));
            if wx == 0 {
                continue;
            }
            if let Some(sample) = image.pixel(sx, sy) {
                let weight = wx * wy;
                let a = weight * u128::from(sample[3]);
                red_sum += u128::from(sample[0]) * a;
                green_sum += u128::from(sample[1]) * a;
                blue_sum += u128::from(sample[2]) * a;
                alpha_sum += a;
                total_weight += weight;
            }
        }
    }
    finish_premultiplied_rgba(red_sum, green_sum, blue_sum, alpha_sum, total_weight)
}

fn checked_dimension(points: f32, scale: f32, axis: &str) -> Result<u32, DocsightError> {
    let pixels = (points * scale).ceil();
    if !pixels.is_finite() || pixels <= 0.0 || pixels > u32::MAX as f32 {
        return Err(DocsightError::InvalidArgument {
            message: format!("raster {axis} is outside the supported range"),
        });
    }
    Ok(pixels as u32)
}

fn raster_limit_with(limit: u64) -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "raster pixels".to_owned(),
        limit,
    }
}

pub fn raster_font_fingerprint() -> String {
    "rustybuzz-0.20.1/outline-v1".to_owned()
}

pub fn glyph_coverage(text: &str) -> Result<f32, DocsightError> {
    let face = docsight_fonts::FontBook::bundled()?.resolve(
        docsight_fonts::DEFAULT_FAMILY,
        false,
        false,
    )?;
    let (covered, count) = face.glyph_coverage(text)?;
    Ok(if count == 0 {
        1.0
    } else {
        covered as f32 / count as f32
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use docsight_layout::TextRunLayout;

    #[test]
    fn outline_glyphs_preserve_case_and_antialiasing() -> Result<(), DocsightError> {
        let page = LaidOutPage {
            number: 1,
            width_pt: 120.0,
            height_pt: 40.0,
            runs: vec![TextRunLayout {
                text: "Café Office".to_owned(),
                font_size: 14.0,
                bold: false,
                italic: false,
                font_family: docsight_fonts::DEFAULT_FAMILY.to_owned(),
                bbox: Rect::new(3.0, 3.0, 115.0, 25.0)?,
                color_argb: 0xff000000,
                baseline: 16.0,
                underline: None,
                strike: None,
                highlight_argb: None,
                rtl: false,
            }],
            borders: Vec::new(),
            images: Vec::new(),
            fills: Vec::new(),
            shapes: Vec::new(),
        };
        let image = rasterize_docx_page(
            &page,
            144,
            None,
            Vec::new(),
            &ByteLru::new(0),
            &BTreeMap::new(),
            &docsight_fonts::FontBook::bundled()?,
            RenderOutputMode::PngAndPixels,
            docsight_core::DEFAULT_MAX_RASTER_PIXELS,
        )?;
        assert!(image.pixels.iter().any(|value| *value > 0 && *value < 255));
        assert_eq!(glyph_coverage("Café")?, 1.0);
        Ok(())
    }

    #[test]
    fn missing_glyphs_are_not_drawn_as_placeholders() -> Result<(), DocsightError> {
        assert_eq!(glyph_coverage("\u{10ffff}")?, 0.0);
        Ok(())
    }

    #[test]
    fn banded_docx_raster_matches_single_band_pixels_and_png() -> Result<(), DocsightError> {
        let page = LaidOutPage {
            number: 1,
            width_pt: 160.0,
            height_pt: 220.0,
            runs: vec![
                TextRunLayout {
                    text: "Sample Heading".to_owned(),
                    font_size: 18.0,
                    bold: true,
                    italic: false,
                    font_family: docsight_fonts::DEFAULT_FAMILY.to_owned(),
                    bbox: Rect::new(10.0, 10.0, 150.0, 36.0)?,
                    color_argb: 0xff112233,
                    baseline: 26.0,
                    underline: Some(Rect::new(10.0, 29.0, 140.0, 30.0)?),
                    strike: None,
                    highlight_argb: Some(0xffeeffcc),
                    rtl: false,
                },
                TextRunLayout {
                    text: "Lower Band Text".to_owned(),
                    font_size: 14.0,
                    bold: false,
                    italic: false,
                    font_family: docsight_fonts::DEFAULT_FAMILY.to_owned(),
                    bbox: Rect::new(12.0, 120.0, 150.0, 144.0)?,
                    color_argb: 0xff000000,
                    baseline: 136.0,
                    underline: None,
                    strike: Some(Rect::new(12.0, 132.0, 120.0, 133.0)?),
                    highlight_argb: None,
                    rtl: false,
                },
            ],
            borders: Vec::new(),
            images: Vec::new(),
            fills: Vec::new(),
            shapes: Vec::new(),
        };
        let fonts = docsight_fonts::FontBook::bundled()?;
        let empty = ByteLru::new(0);
        let bypassed = BTreeMap::new();
        let full = rasterize_docx_page(
            &page,
            144,
            None,
            Vec::new(),
            &empty,
            &bypassed,
            &fonts,
            RenderOutputMode::PngAndPixels,
            docsight_core::DEFAULT_MAX_RASTER_PIXELS,
        )?;
        let mut banded = DocxBandRasterizer::new(
            &page,
            144,
            None,
            &empty,
            &bypassed,
            &fonts,
            docsight_core::DEFAULT_MAX_RASTER_PIXELS,
            64,
        )?;
        let mut stitched = Vec::with_capacity(full.pixels.len());
        let mut y0 = 0_u32;
        while y0 < banded.height() {
            let h = 64_u32.min(banded.height() - y0);
            stitched.extend_from_slice(banded.render_band(y0, h)?);
            y0 += h;
        }
        assert_eq!(stitched, full.pixels);
        let (meta, _, streamed_png) = rasterize_docx_page_to_writer(
            &page,
            144,
            None,
            Vec::new(),
            &empty,
            &bypassed,
            &fonts,
            docsight_core::DEFAULT_MAX_RASTER_PIXELS,
            Vec::new(),
        )?;
        assert_eq!(meta, full.metadata);
        assert_eq!(streamed_png, full.png);
        Ok(())
    }

    fn make_test_canvas(
        width: u32,
        band_y0: i32,
        band_h: u32,
        scale: f32,
        offset_x: f32,
        offset_y: f32,
    ) -> Canvas {
        Canvas {
            width,
            band_y0,
            band_h,
            pixels: vec![255_u8; width as usize * band_h as usize * 3],
            scale,
            offset_x,
            offset_y,
        }
    }

    #[test]
    fn filtered_figure_scaling_preserves_identity_smooths_upscale_and_keeps_alpha_clean()
    -> Result<(), DocsightError> {
        let source = DecodedImage {
            width: 2,
            height: 2,
            rgba: vec![255, 0, 0, 255, 0, 0, 0, 0, 0, 0, 255, 255, 0, 255, 0, 255],
        };
        let mut exact = make_test_canvas(2, 0, 2, 1.0, 0.0, 0.0);
        exact.draw_image(Rect::new(0.0, 0.0, 2.0, 2.0)?, &source);
        assert_eq!(&exact.pixels[0..3], &[255, 0, 0]);
        assert_eq!(&exact.pixels[3..6], &[255, 255, 255]);
        assert_eq!(&exact.pixels[6..9], &[0, 0, 255]);
        assert_eq!(&exact.pixels[9..12], &[0, 255, 0]);

        let mut upscaled = make_test_canvas(4, 0, 1, 1.0, 0.0, 0.0);
        let alpha_edge = DecodedImage {
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 0, 0, 0],
        };
        upscaled.draw_image(Rect::new(0.0, 0.0, 4.0, 1.0)?, &alpha_edge);
        assert_eq!(&upscaled.pixels[0..3], &[255, 0, 0]);
        assert_eq!(&upscaled.pixels[3..6], &[255, 64, 64]);
        assert_eq!(&upscaled.pixels[6..9], &[255, 191, 191]);
        assert_eq!(&upscaled.pixels[9..12], &[255, 255, 255]);

        let mixed_src = DecodedImage {
            width: 2,
            height: 4,
            rgba: vec![
                0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255,
                255, 0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255,
            ],
        };
        let mut mixed = make_test_canvas(4, 0, 2, 1.0, 0.0, 0.0);
        mixed.draw_image(Rect::new(0.0, 0.0, 4.0, 2.0)?, &mixed_src);
        assert_eq!(mixed.pixels[0], 0);
        assert!(mixed.pixels[3] > 0 && mixed.pixels[3] < 128);
        assert!(mixed.pixels[6] > 128 && mixed.pixels[6] < 255);
        assert_eq!(mixed.pixels[9], 255);

        let mut full_band = make_test_canvas(8, 0, 8, 1.0, 0.0, 0.0);
        full_band.draw_image(Rect::new(0.0, 0.0, 8.0, 8.0)?, &source);
        let mut top_band = make_test_canvas(8, 0, 4, 1.0, 0.0, 0.0);
        top_band.draw_image(Rect::new(0.0, 0.0, 8.0, 8.0)?, &source);
        let mut bot_band = make_test_canvas(8, 4, 4, 1.0, 0.0, 0.0);
        bot_band.draw_image(Rect::new(0.0, 0.0, 8.0, 8.0)?, &source);
        let mut stitched = top_band.pixels;
        stitched.extend_from_slice(&bot_band.pixels);
        assert_eq!(stitched, full_band.pixels);
        Ok(())
    }

    #[test]
    fn banded_docx_shapes_raster_matches_single_band_pixels_and_png() -> Result<(), DocsightError> {
        let page = LaidOutPage {
            number: 1,
            width_pt: 160.0,
            height_pt: 220.0,
            runs: Vec::new(),
            borders: Vec::new(),
            images: Vec::new(),
            fills: Vec::new(),
            shapes: vec![
                ShapeLayout {
                    kind: ShapeGeometryKind::Line,
                    rect: Rect::new(10.0, 18.0, 150.0, 22.0)?,
                    line_points: Some((10.0, 20.0, 150.0, 20.0)),
                    fill_argb: None,
                    stroke_argb: Some(0xff11_2233),
                    stroke_width_pt: 2.0,
                    corner_radius_pt: 0.0,
                },
                ShapeLayout {
                    kind: ShapeGeometryKind::Rect,
                    rect: Rect::new(15.0, 30.0, 145.0, 78.0)?,
                    line_points: None,
                    fill_argb: Some(0x8022_66aa),
                    stroke_argb: Some(0xff11_3355),
                    stroke_width_pt: 1.5,
                    corner_radius_pt: 0.0,
                },
                ShapeLayout {
                    kind: ShapeGeometryKind::RoundRect,
                    rect: Rect::new(20.0, 90.0, 140.0, 142.0)?,
                    line_points: None,
                    fill_argb: Some(0xffe0_f0ff),
                    stroke_argb: Some(0xff22_4488),
                    stroke_width_pt: 2.0,
                    corner_radius_pt: 12.0,
                },
                ShapeLayout {
                    kind: ShapeGeometryKind::Ellipse,
                    rect: Rect::new(30.0, 152.0, 130.0, 204.0)?,
                    line_points: None,
                    fill_argb: Some(0xffaa_eecc),
                    stroke_argb: Some(0xff22_6644),
                    stroke_width_pt: 1.5,
                    corner_radius_pt: 0.0,
                },
            ],
        };
        let fonts = docsight_fonts::FontBook::bundled()?;
        let empty = ByteLru::new(0);
        let bypassed = BTreeMap::new();
        let full = rasterize_docx_page(
            &page,
            144,
            None,
            Vec::new(),
            &empty,
            &bypassed,
            &fonts,
            RenderOutputMode::PngAndPixels,
            docsight_core::DEFAULT_MAX_RASTER_PIXELS,
        )?;
        assert!(full.pixels.iter().any(|&channel| channel != 255));
        let mut banded = DocxBandRasterizer::new(
            &page,
            144,
            None,
            &empty,
            &bypassed,
            &fonts,
            docsight_core::DEFAULT_MAX_RASTER_PIXELS,
            53,
        )?;
        let mut stitched = Vec::with_capacity(full.pixels.len());
        let mut y0 = 0_u32;
        while y0 < banded.height() {
            let h = 53_u32.min(banded.height() - y0);
            stitched.extend_from_slice(banded.render_band(y0, h)?);
            y0 += h;
        }
        assert_eq!(stitched, full.pixels);
        Ok(())
    }
}
