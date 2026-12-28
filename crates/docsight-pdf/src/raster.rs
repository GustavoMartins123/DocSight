use crate::content::{
    ClipArena, ClipId, ClipRegion, Color, DisplayCommand, LineCap, LineJoin,
    MAX_FORM_XOBJECT_DEPTH, Matrix, OutlineArena, OutlineId, PageTransform, Paint, PathSegment,
    Point, StrokeStyle, TextRun,
};
use crate::font::GlyphOutline;
use crate::graphics::{
    BlendMode, PatternArena, PatternEntry, PatternId, ShadingArena, ShadingGeometry,
    ShadingPattern, ShadingSpec, SoftMaskArena, SoftMaskId, SoftMaskSubtype, TiledPattern,
};
use crate::images::color_space_to_rgba;
use docsight_core::{ByteLru, DocsightError, Rect};
use std::rc::Rc;

pub const MIN_DPI: u16 = 36;
pub const MAX_DPI: u16 = 600;
pub const MAX_RASTER_PIXELS: u64 = 25_000_000;
pub const DEFAULT_BAND_HEIGHT: u32 = 256;
const TILE_SIZE: i32 = 256;
const COVERAGE_SAMPLES: [(f32, f32); 16] = [
    (0.125, 0.125),
    (0.375, 0.125),
    (0.625, 0.125),
    (0.875, 0.125),
    (0.125, 0.375),
    (0.375, 0.375),
    (0.625, 0.375),
    (0.875, 0.375),
    (0.125, 0.625),
    (0.375, 0.625),
    (0.625, 0.625),
    (0.875, 0.625),
    (0.125, 0.875),
    (0.375, 0.875),
    (0.625, 0.875),
    (0.875, 0.875),
];

pub(crate) struct Raster {
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
    pub pixels: Vec<u8>,
    #[cfg(test)]
    pub culled_commands: usize,
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn rasterize(
    commands: &[DisplayCommand],
    text_runs: &[TextRun],
    clip_arena: &ClipArena,
    outline_arena: &OutlineArena,
    page: Rect,
    target: Rect,
    dpi: u16,
    emit_png: bool,
) -> Result<Raster, DocsightError> {
    let shading_arena = ShadingArena::default();
    let pattern_arena = PatternArena::default();
    let soft_mask_arena = SoftMaskArena::default();
    rasterize_with_budget(
        commands,
        text_runs,
        &[],
        &[],
        clip_arena,
        outline_arena,
        &shading_arena,
        &pattern_arena,
        &soft_mask_arena,
        page,
        target,
        dpi,
        emit_png,
        MAX_RASTER_PIXELS,
        usize::MAX,
    )
}

#[derive(Clone, Copy)]
struct RenderContext<'a> {
    clip_arena: &'a ClipArena,
    outline_arena: &'a OutlineArena,
    shading_arena: &'a ShadingArena,
    pattern_arena: &'a PatternArena,
    soft_mask_arena: &'a SoftMaskArena,
    max_raster_pixels: u64,
}

struct TileBuffer {
    width: u32,
    height: u32,
    bbox: [f64; 4],
    x_step: f64,
    y_step: f64,
    inv_matrix: [f64; 6],
    page_transform: PageTransform,
    rgba: Vec<u8>,
}

impl TileBuffer {
    fn sample_rgba(&self, pdf_x: f32, pdf_y: f32) -> [u8; 4] {
        let px = f64::from(pdf_x);
        let py = f64::from(pdf_y);
        let pat_x = px * self.inv_matrix[0] + py * self.inv_matrix[2] + self.inv_matrix[4];
        let pat_y = px * self.inv_matrix[1] + py * self.inv_matrix[3] + self.inv_matrix[5];
        if !pat_x.is_finite() || !pat_y.is_finite() {
            return [0, 0, 0, 0];
        }
        let bw = self.bbox[2] - self.bbox[0];
        let bh = self.bbox[3] - self.bbox[1];
        let cell_x = (pat_x - self.bbox[0]).rem_euclid(self.x_step.abs());
        let cell_y = (pat_y - self.bbox[1]).rem_euclid(self.y_step.abs());
        if cell_x < 0.0 || cell_x >= bw || cell_y < 0.0 || cell_y >= bh {
            return [0, 0, 0, 0];
        }
        let u = cell_x / bw;
        let v = cell_y / bh;
        let tx = ((u * f64::from(self.width)).floor() as u32).min(self.width.saturating_sub(1));
        let ty = (((1.0 - v) * f64::from(self.height)).floor() as u32)
            .min(self.height.saturating_sub(1));
        let idx = (ty as usize * self.width as usize + tx as usize) * 4;
        if let Some(slot) = self.rgba.get(idx..idx + 4) {
            [slot[0], slot[1], slot[2], slot[3]]
        } else {
            [0, 0, 0, 0]
        }
    }
}

enum PatternSampler<'a> {
    Tiled(Rc<TileBuffer>),
    Shading(&'a ShadingPattern),
}

impl PatternSampler<'_> {
    fn page_transform(&self) -> PageTransform {
        match self {
            Self::Tiled(tile) => tile.page_transform,
            Self::Shading(pat) => pat.page_transform,
        }
    }

    fn sample_rgba(
        &self,
        pdf_x: f32,
        pdf_y: f32,
        fn_scratch: &mut Vec<f32>,
        fn_out: &mut Vec<f32>,
    ) -> Result<[u8; 4], DocsightError> {
        match self {
            Self::Tiled(tile) => Ok(tile.sample_rgba(pdf_x, pdf_y)),
            Self::Shading(pat) => {
                if !pat.alpha.is_finite() || pat.alpha <= 0.0 {
                    return Ok([0, 0, 0, 0]);
                }
                let px = f64::from(pdf_x);
                let py = f64::from(pdf_y);
                let sx = px * pat.inv_matrix[0] + py * pat.inv_matrix[2] + pat.inv_matrix[4];
                let sy = px * pat.inv_matrix[1] + py * pat.inv_matrix[3] + pat.inv_matrix[5];
                if !sx.is_finite() || !sy.is_finite() {
                    return Ok([0, 0, 0, 0]);
                }
                if let Some([bx0, by0, bx1, by1]) = pat.shading.bbox
                    && (sx < bx0 || sx > bx1 || sy < by0 || sy > by1)
                {
                    let Some(bg) = pat.shading.background else {
                        return Ok([0, 0, 0, 0]);
                    };
                    let alpha = (255.0 * pat.alpha.clamp(0.0, 1.0))
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    return Ok([bg.red, bg.green, bg.blue, alpha]);
                }
                let Some(rgba) = eval_shading_rgba(&pat.shading, sx, sy, true, fn_scratch, fn_out)?
                else {
                    return Ok([0, 0, 0, 0]);
                };
                let alpha = (f32::from(rgba[3]) * pat.alpha.clamp(0.0, 1.0))
                    .round()
                    .clamp(0.0, 255.0) as u8;
                Ok([rgba[0], rgba[1], rgba[2], alpha])
            }
        }
    }
}

struct BandCaches {
    mask_max_bytes: usize,
    mask_cache: ByteLru<SoftMaskId, Rc<Vec<u8>>>,
    pattern_cache: ByteLru<(PatternId, u32), Rc<TileBuffer>>,
}

impl BandCaches {
    fn new(pattern_max_bytes: usize, mask_max_bytes: usize) -> Self {
        Self {
            mask_max_bytes,
            mask_cache: ByteLru::new(mask_max_bytes),
            pattern_cache: ByteLru::new(pattern_max_bytes),
        }
    }

    fn current_bytes(&self) -> usize {
        self.mask_cache
            .current_bytes()
            .saturating_add(self.pattern_cache.current_bytes())
    }

    fn trim_to_fraction(&mut self, retain_fraction: f64) -> usize {
        self.mask_cache
            .trim_to_fraction(retain_fraction)
            .saturating_add(self.pattern_cache.trim_to_fraction(retain_fraction))
    }

    fn take_for_subrender(&mut self) -> Self {
        Self {
            mask_max_bytes: self.mask_max_bytes,
            mask_cache: ByteLru::new(self.mask_max_bytes),
            pattern_cache: std::mem::replace(&mut self.pattern_cache, ByteLru::new(0)),
        }
    }

    fn restore_after_subrender(&mut self, sub_caches: Self) {
        self.pattern_cache = sub_caches.pattern_cache;
    }
}

pub(crate) struct PdfBandRasterizer<'a> {
    commands: &'a [DisplayCommand],
    text_runs: &'a [TextRun],
    ap_commands: &'a [DisplayCommand],
    ap_text_runs: &'a [TextRun],
    clip_arena: &'a ClipArena,
    outline_arena: &'a OutlineArena,
    shading_arena: &'a ShadingArena,
    pattern_arena: &'a PatternArena,
    soft_mask_arena: &'a SoftMaskArena,
    max_raster_pixels: u64,
    width: u32,
    height: u32,
    canvas: Canvas,
    caches: BandCaches,
    #[cfg(test)]
    seen_visible: Vec<bool>,
}

impl<'a> PdfBandRasterizer<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        commands: &'a [DisplayCommand],
        text_runs: &'a [TextRun],
        ap_commands: &'a [DisplayCommand],
        ap_text_runs: &'a [TextRun],
        clip_arena: &'a ClipArena,
        outline_arena: &'a OutlineArena,
        shading_arena: &'a ShadingArena,
        pattern_arena: &'a PatternArena,
        soft_mask_arena: &'a SoftMaskArena,
        page: Rect,
        target: Rect,
        dpi: u16,
        max_raster_pixels: u64,
        glyph_cache_bytes: usize,
        initial_band_height: u32,
    ) -> Result<Self, DocsightError> {
        if dpi < MIN_DPI {
            return Err(DocsightError::InvalidArgument {
                message: format!("DPI must be at least {MIN_DPI}"),
            });
        }
        if target.x0 < page.x0 || target.y0 < page.y0 || target.x1 > page.x1 || target.y1 > page.y1
        {
            return Err(DocsightError::InvalidArgument {
                message: "crop rectangle must be fully inside the PDF page".to_owned(),
            });
        }
        if initial_band_height == 0 {
            return Err(DocsightError::InvalidArgument {
                message: "raster band height must be at least 1 row".to_owned(),
            });
        }
        let scale = f32::from(dpi) / 72.0;
        let width = checked_dimension(target.width(), scale, "width")?;
        let height = checked_dimension(target.height(), scale, "height")?;
        let pixels = u64::from(width)
            .checked_mul(u64::from(height))
            .ok_or_else(|| raster_limit_with(max_raster_pixels))?;
        if pixels > max_raster_pixels {
            return Err(raster_limit_with(max_raster_pixels));
        }
        let alloc_band_h = initial_band_height.min(height);
        let band_bytes = usize::try_from(width)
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
            commands,
            text_runs,
            ap_commands,
            ap_text_runs,
            clip_arena,
            outline_arena,
            shading_arena,
            pattern_arena,
            soft_mask_arena,
            max_raster_pixels,
            width,
            height,
            canvas: Canvas {
                width,
                band_y0: 0,
                band_h: alloc_band_h,
                channels: 3,
                pixels: band_pixels,
                scale,
                dpi,
                offset_x: target.x0,
                offset_y: target.y0,
                fill_scratch: FillScratch::default(),
                stroke_scratch: StrokeScratch::default(),
                glyph_cache: GlyphBitmapCache::with_max_bytes(glyph_cache_bytes),
                culled_commands: 0,
            },
            caches: BandCaches::new(glyph_cache_bytes, glyph_cache_bytes),
            #[cfg(test)]
            seen_visible: vec![false; commands.len()],
        })
    }

    pub(crate) fn width(&self) -> u32 {
        self.width
    }

    pub(crate) fn height(&self) -> u32 {
        self.height
    }

    pub(crate) fn glyph_cache_bytes(&self) -> usize {
        self.canvas
            .glyph_cache
            .current_bytes()
            .saturating_add(self.caches.current_bytes())
    }

    pub(crate) fn trim_caches_to_fraction(&mut self, retain_fraction: f64) -> usize {
        self.canvas
            .glyph_cache
            .trim_to_fraction(retain_fraction)
            .saturating_add(self.caches.trim_to_fraction(retain_fraction))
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
            .ok_or_else(|| raster_limit_with(u64::from(u32::MAX)))?;
        if self.canvas.pixels.len() < byte_len {
            let extra = byte_len.saturating_sub(self.canvas.pixels.len());
            self.canvas
                .pixels
                .try_reserve_exact(extra)
                .map_err(|_| raster_limit_with(u64::from(u32::MAX)))?;
            self.canvas.pixels.resize(byte_len, 255);
        }
        self.canvas.pixels[..byte_len].fill(255);
        self.canvas.band_y0 =
            i32::try_from(y0).map_err(|_| raster_limit_with(u64::from(u32::MAX)))?;
        self.canvas.band_h = active_h;
        self.caches.mask_cache.clear();
        let ctx = RenderContext {
            clip_arena: self.clip_arena,
            outline_arena: self.outline_arena,
            shading_arena: self.shading_arena,
            pattern_arena: self.pattern_arena,
            soft_mask_arena: self.soft_mask_arena,
            max_raster_pixels: self.max_raster_pixels,
        };
        #[cfg(test)]
        let mut seen_visible = std::mem::take(&mut self.seen_visible);
        render_command_list(
            &mut self.canvas,
            self.commands,
            self.text_runs,
            ctx,
            &mut self.caches,
            0,
            #[cfg(test)]
            Some(&mut seen_visible),
        )?;
        #[cfg(test)]
        {
            self.seen_visible = seen_visible;
        }
        if !self.ap_commands.is_empty() {
            render_command_list(
                &mut self.canvas,
                self.ap_commands,
                self.ap_text_runs,
                ctx,
                &mut self.caches,
                0,
                #[cfg(test)]
                None,
            )?;
        }
        Ok(&self.canvas.pixels[..byte_len])
    }

    #[cfg(test)]
    pub(crate) fn culled_commands(&self) -> usize {
        self.seen_visible
            .iter()
            .filter(|visible| !**visible)
            .count()
    }
}

#[allow(clippy::too_many_arguments)]
fn render_command_list(
    canvas: &mut Canvas,
    commands: &[DisplayCommand],
    text_runs: &[TextRun],
    ctx: RenderContext<'_>,
    caches: &mut BandCaches,
    depth: usize,
    #[cfg(test)] mut seen_visible: Option<&mut [bool]>,
) -> Result<(), DocsightError> {
    if depth > MAX_FORM_XOBJECT_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF graphics compositing nesting depth".to_owned(),
            limit: MAX_FORM_XOBJECT_DEPTH as u64,
        });
    }
    for (command_index, command) in commands.iter().enumerate() {
        let before_culled = canvas.culled_commands;
        match command {
            DisplayCommand::Text(run_index) => {
                let run =
                    text_runs
                        .get(*run_index)
                        .ok_or_else(|| DocsightError::BackendFailure {
                            backend: "docsight-pdf".to_owned(),
                            message: "text display command referenced an unknown text run"
                                .to_owned(),
                        })?;
                let mask = match run.soft_mask {
                    Some(mask_id) => Some(ensure_soft_mask(
                        mask_id,
                        ctx,
                        canvas.width,
                        canvas.band_y0,
                        canvas.band_h,
                        canvas.scale,
                        canvas.dpi,
                        canvas.offset_x,
                        canvas.offset_y,
                        caches,
                        depth,
                    )?),
                    None => None,
                };
                let fill_pat = match run.fill_pattern {
                    Some(pat_id) => Some(ensure_pattern_sampler(
                        pat_id,
                        ctx,
                        canvas.scale,
                        caches,
                        depth,
                    )?),
                    None => None,
                };
                let stroke_pat = match run.stroke_pattern {
                    Some(pat_id) => Some(ensure_pattern_sampler(
                        pat_id,
                        ctx,
                        canvas.scale,
                        caches,
                        depth,
                    )?),
                    None => None,
                };
                canvas.draw_text(
                    run,
                    ctx.clip_arena,
                    ctx.outline_arena,
                    mask.as_deref().map(Vec::as_slice),
                    fill_pat.as_ref(),
                    stroke_pat.as_ref(),
                )?;
            }
            DisplayCommand::Image {
                image,
                bbox,
                matrix,
                page_transform,
                fill_alpha,
                blend_mode,
                soft_mask,
                clips,
                ..
            } => {
                let image = image
                    .as_ref()
                    .ok_or_else(|| DocsightError::BackendFailure {
                        backend: "docsight-pdf".to_owned(),
                        message: "image XObject was not decoded for rasterization".to_owned(),
                    })?;
                if !canvas.rect_visible(bbox.x0, bbox.y0, bbox.x1, bbox.y1) {
                    canvas.culled_commands += 1;
                } else {
                    let mask = match *soft_mask {
                        Some(mask_id) => Some(ensure_soft_mask(
                            mask_id,
                            ctx,
                            canvas.width,
                            canvas.band_y0,
                            canvas.band_h,
                            canvas.scale,
                            canvas.dpi,
                            canvas.offset_x,
                            canvas.offset_y,
                            caches,
                            depth,
                        )?),
                        None => None,
                    };
                    canvas.draw_image(
                        image,
                        *bbox,
                        *matrix,
                        *page_transform,
                        *fill_alpha,
                        *blend_mode,
                        mask.as_deref().map(Vec::as_slice),
                        clips,
                        ctx.clip_arena,
                    )?;
                }
            }
            DisplayCommand::Fill {
                path,
                paint,
                even_odd,
                blend_mode,
                soft_mask,
                pattern,
                clips,
                ..
            } => {
                if let Some((min_x, min_y, max_x, max_y)) = path_bounds(path)
                    && !canvas.rect_visible(min_x, min_y, max_x, max_y)
                {
                    canvas.culled_commands += 1;
                } else {
                    let mask = match *soft_mask {
                        Some(mask_id) => Some(ensure_soft_mask(
                            mask_id,
                            ctx,
                            canvas.width,
                            canvas.band_y0,
                            canvas.band_h,
                            canvas.scale,
                            canvas.dpi,
                            canvas.offset_x,
                            canvas.offset_y,
                            caches,
                            depth,
                        )?),
                        None => None,
                    };
                    let tile = match *pattern {
                        Some(pat_id) => Some(ensure_pattern_sampler(
                            pat_id,
                            ctx,
                            canvas.scale,
                            caches,
                            depth,
                        )?),
                        None => None,
                    };
                    canvas.fill_path(
                        path,
                        *paint,
                        *even_odd,
                        *blend_mode,
                        mask.as_deref().map(Vec::as_slice),
                        tile.as_ref(),
                        clips,
                        ctx.clip_arena,
                    )?;
                }
            }
            DisplayCommand::Stroke {
                path,
                paint,
                style,
                blend_mode,
                soft_mask,
                pattern,
                clips,
                ..
            } => {
                let mut culled = false;
                if let Some((min_x, min_y, max_x, max_y)) = path_bounds(path) {
                    let expansion = canvas.stroke_half_width(style) * style.miter_limit.max(1.5)
                        + 1.0 / canvas.scale;
                    if !canvas.rect_visible(
                        min_x - expansion,
                        min_y - expansion,
                        max_x + expansion,
                        max_y + expansion,
                    ) {
                        canvas.culled_commands += 1;
                        culled = true;
                    }
                }
                if !culled {
                    let mask = match *soft_mask {
                        Some(mask_id) => Some(ensure_soft_mask(
                            mask_id,
                            ctx,
                            canvas.width,
                            canvas.band_y0,
                            canvas.band_h,
                            canvas.scale,
                            canvas.dpi,
                            canvas.offset_x,
                            canvas.offset_y,
                            caches,
                            depth,
                        )?),
                        None => None,
                    };
                    let tile = match *pattern {
                        Some(pat_id) => Some(ensure_pattern_sampler(
                            pat_id,
                            ctx,
                            canvas.scale,
                            caches,
                            depth,
                        )?),
                        None => None,
                    };
                    canvas.stroke_path(
                        path,
                        *paint,
                        style,
                        *blend_mode,
                        mask.as_deref().map(Vec::as_slice),
                        tile.as_ref(),
                        clips,
                        ctx.clip_arena,
                    )?;
                }
            }
            DisplayCommand::Shading {
                shading,
                ctm,
                page_transform,
                fill_alpha,
                blend_mode,
                soft_mask,
                clips,
                ..
            } => {
                let spec = ctx.shading_arena.get(*shading).ok_or_else(|| {
                    DocsightError::BackendFailure {
                        backend: "docsight-pdf".to_owned(),
                        message: "shading display command referenced an unknown shading".to_owned(),
                    }
                })?;
                let mask = match *soft_mask {
                    Some(mask_id) => Some(ensure_soft_mask(
                        mask_id,
                        ctx,
                        canvas.width,
                        canvas.band_y0,
                        canvas.band_h,
                        canvas.scale,
                        canvas.dpi,
                        canvas.offset_x,
                        canvas.offset_y,
                        caches,
                        depth,
                    )?),
                    None => None,
                };
                canvas.draw_shading(
                    spec,
                    *ctm,
                    *page_transform,
                    *fill_alpha,
                    *blend_mode,
                    mask.as_deref().map(Vec::as_slice),
                    clips,
                    ctx.clip_arena,
                )?;
            }
        }
        #[cfg(test)]
        if let Some(seen) = seen_visible.as_deref_mut()
            && canvas.culled_commands == before_culled
        {
            seen[command_index] = true;
        }
        #[cfg(not(test))]
        let _ = (command_index, before_culled);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn ensure_soft_mask(
    id: SoftMaskId,
    ctx: RenderContext<'_>,
    width: u32,
    band_y0: i32,
    band_h: u32,
    scale: f32,
    dpi: u16,
    offset_x: f32,
    offset_y: f32,
    caches: &mut BandCaches,
    depth: usize,
) -> Result<Rc<Vec<u8>>, DocsightError> {
    if let Some(existing) = caches.mask_cache.get(&id) {
        return Ok(Rc::clone(existing));
    }
    if depth >= MAX_FORM_XOBJECT_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF soft mask nesting depth".to_owned(),
            limit: MAX_FORM_XOBJECT_DEPTH as u64,
        });
    }
    let spec = ctx
        .soft_mask_arena
        .get(id)
        .ok_or_else(|| DocsightError::BackendFailure {
            backend: "docsight-pdf".to_owned(),
            message: "soft mask reference missing from arena".to_owned(),
        })?;
    let pixel_count = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(band_h as usize))
        .ok_or_else(|| raster_limit_with(ctx.max_raster_pixels))?;
    let rgba_len = pixel_count
        .checked_mul(4)
        .ok_or_else(|| raster_limit_with(ctx.max_raster_pixels))?;
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(rgba_len)
        .map_err(|_| raster_limit_with(ctx.max_raster_pixels))?;
    match spec.subtype {
        SoftMaskSubtype::Alpha => {
            pixels.resize(rgba_len, 0);
        }
        SoftMaskSubtype::Luminosity => {
            let [br, bg, bb] = spec.backdrop_rgb;
            pixels.resize(rgba_len, 0);
            for slot in pixels.chunks_exact_mut(4) {
                slot[0] = br;
                slot[1] = bg;
                slot[2] = bb;
                slot[3] = 255;
            }
        }
    }
    let mut sub_canvas = Canvas {
        width,
        band_y0,
        band_h,
        channels: 4,
        pixels,
        scale,
        dpi,
        offset_x,
        offset_y,
        fill_scratch: FillScratch::default(),
        stroke_scratch: StrokeScratch::default(),
        glyph_cache: GlyphBitmapCache::with_max_bytes(0),
        culled_commands: 0,
    };
    let mut sub_caches = caches.take_for_subrender();
    let render_res = render_command_list(
        &mut sub_canvas,
        &spec.commands,
        &spec.text_runs,
        ctx,
        &mut sub_caches,
        depth + 1,
        #[cfg(test)]
        None,
    );
    caches.restore_after_subrender(sub_caches);
    render_res?;
    let mut mask = Vec::new();
    mask.try_reserve_exact(pixel_count)
        .map_err(|_| raster_limit_with(ctx.max_raster_pixels))?;
    let mut tr_out = Vec::new();
    for slot in sub_canvas.pixels.chunks_exact(4) {
        let mut alpha = match spec.subtype {
            SoftMaskSubtype::Alpha => slot[3],
            SoftMaskSubtype::Luminosity => {
                (0.30 * f32::from(slot[0]) + 0.59 * f32::from(slot[1]) + 0.11 * f32::from(slot[2]))
                    .round()
                    .clamp(0.0, 255.0) as u8
            }
        };
        if let Some(transfer) = &spec.transfer {
            transfer.eval(&[f32::from(alpha) / 255.0], &mut tr_out)?;
            if let Some(&mapped) = tr_out.first() {
                alpha = (mapped.clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }
        mask.push(alpha);
    }
    let entry_bytes = mask.len().saturating_add(std::mem::size_of::<Vec<u8>>());
    let rc = Rc::new(mask);
    caches.mask_cache.insert(id, Rc::clone(&rc), entry_bytes);
    Ok(rc)
}

fn invert_matrix_f64(m: Matrix) -> Option<[f64; 6]> {
    let a = f64::from(m.a);
    let b = f64::from(m.b);
    let c = f64::from(m.c);
    let d = f64::from(m.d);
    let e = f64::from(m.e);
    let f = f64::from(m.f);
    let det = a * d - b * c;
    if !det.is_finite() || det.abs() <= 1e-12 {
        return None;
    }
    let inv = 1.0 / det;
    let out = [
        d * inv,
        -b * inv,
        -c * inv,
        a * inv,
        (c * f - d * e) * inv,
        (b * e - a * f) * inv,
    ];
    out.iter().all(|v| v.is_finite()).then_some(out)
}

fn ensure_pattern_sampler<'a>(
    id: PatternId,
    ctx: RenderContext<'a>,
    page_scale: f32,
    caches: &mut BandCaches,
    depth: usize,
) -> Result<PatternSampler<'a>, DocsightError> {
    let entry = ctx
        .pattern_arena
        .get(id)
        .ok_or_else(|| DocsightError::BackendFailure {
            backend: "docsight-pdf".to_owned(),
            message: "pattern reference missing from arena".to_owned(),
        })?;
    match entry {
        PatternEntry::Tiled(pat) => {
            ensure_tiled_pattern_buffer(id, pat, ctx, page_scale, caches, depth)
                .map(PatternSampler::Tiled)
        }
        PatternEntry::Shading(pat) => Ok(PatternSampler::Shading(pat)),
    }
}

fn ensure_tiled_pattern_buffer(
    id: PatternId,
    pat: &TiledPattern,
    ctx: RenderContext<'_>,
    page_scale: f32,
    caches: &mut BandCaches,
    depth: usize,
) -> Result<Rc<TileBuffer>, DocsightError> {
    if depth >= MAX_FORM_XOBJECT_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF tiling pattern nesting depth".to_owned(),
            limit: MAX_FORM_XOBJECT_DEPTH as u64,
        });
    }
    let sx = f64::from(pat.matrix.a).hypot(f64::from(pat.matrix.b))
        * f64::from(pat.page_transform.user_unit)
        * f64::from(page_scale);
    let sy = f64::from(pat.matrix.c).hypot(f64::from(pat.matrix.d))
        * f64::from(pat.page_transform.user_unit)
        * f64::from(page_scale);
    let tile_scale = sx.max(sy).max(1e-3);
    if !tile_scale.is_finite() {
        return Err(DocsightError::MalformedDocument {
            message: "PDF tiling pattern scale is not finite".to_owned(),
        });
    }
    let scale_key = (tile_scale as f32).to_bits();
    if let Some(existing) = caches.pattern_cache.get(&(id, scale_key)) {
        return Ok(Rc::clone(existing));
    }
    let bw = pat.bbox[2] - pat.bbox[0];
    let bh = pat.bbox[3] - pat.bbox[1];
    let tile_w_f = (bw * tile_scale).ceil().max(1.0);
    let tile_h_f = (bh * tile_scale).ceil().max(1.0);
    if !tile_w_f.is_finite()
        || !tile_h_f.is_finite()
        || tile_w_f > f64::from(u32::MAX)
        || tile_h_f > f64::from(u32::MAX)
    {
        return Err(raster_limit_with(ctx.max_raster_pixels));
    }
    let tile_w = tile_w_f as u32;
    let tile_h = tile_h_f as u32;
    let pixel_count = u64::from(tile_w)
        .checked_mul(u64::from(tile_h))
        .ok_or_else(|| raster_limit_with(ctx.max_raster_pixels))?;
    if pixel_count > ctx.max_raster_pixels {
        return Err(raster_limit_with(ctx.max_raster_pixels));
    }
    let byte_len = usize::try_from(pixel_count)
        .ok()
        .and_then(|c| c.checked_mul(4))
        .ok_or_else(|| raster_limit_with(ctx.max_raster_pixels))?;
    let inv_matrix =
        invert_matrix_f64(pat.matrix).ok_or_else(|| DocsightError::MalformedDocument {
            message: "PDF tiling pattern matrix is singular".to_owned(),
        })?;
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(byte_len)
        .map_err(|_| raster_limit_with(ctx.max_raster_pixels))?;
    pixels.resize(byte_len, 0);
    let dpi = ((tile_scale * 72.0).round().clamp(1.0, f64::from(u16::MAX))) as u16;
    let mut sub_canvas = Canvas {
        width: tile_w,
        band_y0: 0,
        band_h: tile_h,
        channels: 4,
        pixels,
        scale: tile_scale as f32,
        dpi,
        offset_x: 0.0,
        offset_y: 0.0,
        fill_scratch: FillScratch::default(),
        stroke_scratch: StrokeScratch::default(),
        glyph_cache: GlyphBitmapCache::with_max_bytes(0),
        culled_commands: 0,
    };
    let mut sub_caches = caches.take_for_subrender();
    let render_res = render_command_list(
        &mut sub_canvas,
        &pat.commands,
        &pat.text_runs,
        ctx,
        &mut sub_caches,
        depth + 1,
        #[cfg(test)]
        None,
    );
    caches.restore_after_subrender(sub_caches);
    render_res?;
    let entry_bytes = sub_canvas
        .pixels
        .len()
        .saturating_add(std::mem::size_of::<TileBuffer>());
    let buffer = Rc::new(TileBuffer {
        width: tile_w,
        height: tile_h,
        bbox: pat.bbox,
        x_step: pat.x_step,
        y_step: pat.y_step,
        inv_matrix,
        page_transform: pat.page_transform,
        rgba: sub_canvas.pixels,
    });
    caches
        .pattern_cache
        .insert((id, scale_key), Rc::clone(&buffer), entry_bytes);
    Ok(buffer)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rasterize_to_png_writer_with_budget<W: std::io::Write>(
    commands: &[DisplayCommand],
    text_runs: &[TextRun],
    ap_commands: &[DisplayCommand],
    ap_text_runs: &[TextRun],
    clip_arena: &ClipArena,
    outline_arena: &OutlineArena,
    shading_arena: &ShadingArena,
    pattern_arena: &PatternArena,
    soft_mask_arena: &SoftMaskArena,
    page: Rect,
    target: Rect,
    dpi: u16,
    max_raster_pixels: u64,
    glyph_cache_bytes: usize,
    band_height: u32,
    writer: W,
) -> Result<(u32, u32, W), DocsightError> {
    let mut rasterizer = PdfBandRasterizer::new(
        commands,
        text_runs,
        ap_commands,
        ap_text_runs,
        clip_arena,
        outline_arena,
        shading_arena,
        pattern_arena,
        soft_mask_arena,
        page,
        target,
        dpi,
        max_raster_pixels,
        glyph_cache_bytes,
        band_height,
    )?;
    let width = rasterizer.width();
    let height = rasterizer.height();
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(3))
        .ok_or_else(|| raster_limit_with(max_raster_pixels))?;
    let mut png_writer = docsight_core::PngStreamWriter::new_rgb(writer, width, height)?;
    let mut y0 = 0_u32;
    while y0 < height {
        let active_h = band_height.min(height - y0);
        let band = rasterizer.render_band(y0, active_h)?;
        for row in band.chunks_exact(row_bytes) {
            png_writer.write_row(row)?;
        }
        y0 += active_h;
    }
    let writer = png_writer.finish()?;
    Ok((width, height, writer))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rasterize_with_budget(
    commands: &[DisplayCommand],
    text_runs: &[TextRun],
    ap_commands: &[DisplayCommand],
    ap_text_runs: &[TextRun],
    clip_arena: &ClipArena,
    outline_arena: &OutlineArena,
    shading_arena: &ShadingArena,
    pattern_arena: &PatternArena,
    soft_mask_arena: &SoftMaskArena,
    page: Rect,
    target: Rect,
    dpi: u16,
    emit_png: bool,
    max_raster_pixels: u64,
    glyph_cache_bytes: usize,
) -> Result<Raster, DocsightError> {
    let mut rasterizer = PdfBandRasterizer::new(
        commands,
        text_runs,
        ap_commands,
        ap_text_runs,
        clip_arena,
        outline_arena,
        shading_arena,
        pattern_arena,
        soft_mask_arena,
        page,
        target,
        dpi,
        max_raster_pixels,
        glyph_cache_bytes,
        DEFAULT_BAND_HEIGHT,
    )?;
    let width = rasterizer.width();
    let height = rasterizer.height();
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(3))
        .ok_or_else(|| raster_limit_with(max_raster_pixels))?;
    let total_bytes = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| raster_limit_with(max_raster_pixels))?;
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(total_bytes)
        .map_err(|_| raster_limit_with(max_raster_pixels))?;
    let mut png_writer = if emit_png {
        Some(docsight_core::PngStreamWriter::new_rgb(
            Vec::new(),
            width,
            height,
        )?)
    } else {
        None
    };
    let mut y0 = 0_u32;
    while y0 < height {
        let active_h = DEFAULT_BAND_HEIGHT.min(height - y0);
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
        Some(writer) => writer.finish()?,
        None => Vec::new(),
    };
    Ok(Raster {
        width,
        height,
        png,
        pixels,
        #[cfg(test)]
        culled_commands: rasterizer.culled_commands(),
    })
}

fn path_bounds(path: &[PathSegment]) -> Option<(f32, f32, f32, f32)> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut has_point = false;
    let mut cursor_valid = false;
    let mut extend = |point: Point| {
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
        has_point = true;
    };
    for segment in path {
        match *segment {
            PathSegment::Move(point) => {
                extend(point);
                cursor_valid = true;
            }
            PathSegment::Line(point) => {
                if !cursor_valid {
                    return None;
                }
                extend(point);
            }
            PathSegment::Cubic(first, second, end) => {
                if !cursor_valid {
                    return None;
                }
                extend(first);
                extend(second);
                extend(end);
            }
            PathSegment::Close => {}
        }
    }
    (has_point && min_x.is_finite() && min_y.is_finite() && max_x.is_finite() && max_y.is_finite())
        .then_some((min_x, min_y, max_x, max_y))
}

fn argb_paint(argb: u32) -> Paint {
    Paint {
        color: Color {
            red: ((argb >> 16) & 0xff) as u8,
            green: ((argb >> 8) & 0xff) as u8,
            blue: (argb & 0xff) as u8,
        },
        alpha: ((argb >> 24) & 0xff) as f32 / 255.0,
    }
}

fn fill_glyph_contours(
    glyph: &GlyphOutline,
    origin_x: f32,
    baseline_y: f32,
    scale_x: f32,
    scale_y: f32,
    contours: &mut Vec<Vec<Point>>,
    pool: &mut Vec<Vec<Point>>,
) {
    for mut existing in contours.drain(..) {
        existing.clear();
        pool.push(existing);
    }
    for contour in &glyph.contours {
        let mut points = pool.pop().unwrap_or_default();
        points.reserve(contour.len());
        for point in contour {
            points.push(Point {
                x: origin_x + point.x * scale_x,
                y: baseline_y - point.y * scale_y,
            });
        }
        contours.push(points);
    }
}

fn fill_glyph_contours_rotated(
    glyph: &GlyphOutline,
    origin: Point,
    scale_x: f32,
    scale_y: f32,
    rotation: u16,
    contours: &mut Vec<Vec<Point>>,
    pool: &mut Vec<Vec<Point>>,
) {
    for mut existing in contours.drain(..) {
        existing.clear();
        pool.push(existing);
    }
    for contour in &glyph.contours {
        let mut points = pool.pop().unwrap_or_default();
        points.reserve(contour.len());
        for point in contour {
            let dx = point.x * scale_x;
            let dy = point.y * scale_y;
            let rotated = match rotation {
                90 => Point {
                    x: origin.x + dy,
                    y: origin.y + dx,
                },
                180 => Point {
                    x: origin.x - dx,
                    y: origin.y + dy,
                },
                270 => Point {
                    x: origin.x - dy,
                    y: origin.y - dx,
                },
                _ => Point {
                    x: origin.x + dx,
                    y: origin.y - dy,
                },
            };
            points.push(rotated);
        }
        contours.push(points);
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct GlyphCacheKey {
    outline: OutlineId,
    scale_x_bits: u32,
    scale_y_bits: u32,
    sub_x: u8,
    sub_y: u8,
}

struct GlyphBitmap {
    left: i32,
    top: i32,
    width: usize,
    height: usize,
    alpha: Vec<u8>,
}

struct GlyphBitmapCache {
    lru: ByteLru<GlyphCacheKey, GlyphBitmap>,
}

impl Default for GlyphBitmapCache {
    fn default() -> Self {
        Self::with_max_bytes(usize::MAX)
    }
}

impl GlyphBitmapCache {
    fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            lru: ByteLru::new(max_bytes),
        }
    }

    fn max_bytes(&self) -> usize {
        self.lru.max_bytes()
    }

    fn get(&mut self, key: &GlyphCacheKey) -> Option<&GlyphBitmap> {
        self.lru.get(key)
    }

    fn insert(&mut self, key: GlyphCacheKey, bitmap: GlyphBitmap) {
        let entry_bytes = bitmap
            .alpha
            .len()
            .saturating_add(std::mem::size_of::<GlyphBitmap>());
        self.lru.insert(key, bitmap, entry_bytes);
    }

    fn current_bytes(&self) -> usize {
        self.lru.current_bytes()
    }

    fn trim_to_fraction(&mut self, retain_fraction: f64) -> usize {
        self.lru.trim_to_fraction(retain_fraction)
    }
}

struct ScanEdge {
    start: Point,
    end: Point,
    min_y: f32,
    max_y: f32,
    ordinal: usize,
}

#[derive(Default)]
struct FillScratch {
    edges: Vec<ScanEdge>,
    active_edges: Vec<usize>,
    next_edge: usize,
    crossings: Vec<(f32, i32, usize)>,
    spans: Vec<(f32, f32)>,
    coverage: Vec<u8>,
    alpha_row: Vec<u16>,
    contours: Vec<Vec<Point>>,
    contour_pool: Vec<Vec<Point>>,
    stroke_path: Vec<PathSegment>,
}

#[derive(Default)]
struct StrokeScratch {
    masks: Vec<u16>,
    subpaths: Vec<Vec<Point>>,
    pieces: Vec<StrokePiece>,
    point_pool: Vec<Vec<Point>>,
    dash_effective: Vec<f32>,
    alpha_row: Vec<u16>,
}

struct Canvas {
    width: u32,
    band_y0: i32,
    band_h: u32,
    channels: usize,
    pixels: Vec<u8>,
    scale: f32,
    dpi: u16,
    offset_x: f32,
    offset_y: f32,
    fill_scratch: FillScratch,
    stroke_scratch: StrokeScratch,
    glyph_cache: GlyphBitmapCache,
    culled_commands: usize,
}

impl Canvas {
    fn band_y1(&self) -> i32 {
        self.band_y0.saturating_add(self.band_h as i32)
    }

    fn rect_visible(&self, min_x: f32, min_y: f32, max_x: f32, max_y: f32) -> bool {
        if !min_x.is_finite()
            || !min_y.is_finite()
            || !max_x.is_finite()
            || !max_y.is_finite()
            || min_x > max_x
            || min_y > max_y
        {
            return false;
        }
        let x0 = self.pixel_floor_x(min_x).max(0);
        let y0 = self.pixel_floor_y(min_y).max(self.band_y0);
        let x1 = self.pixel_ceil_x(max_x).min(self.width as i32);
        let y1 = self.pixel_ceil_y(max_y).min(self.band_y1());
        x1 > x0 && y1 > y0
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_image(
        &mut self,
        image: &docsight_core::DecodedImage,
        bbox: Rect,
        matrix: Matrix,
        page_transform: PageTransform,
        fill_alpha: f32,
        blend_mode: BlendMode,
        mask: Option<&[u8]>,
        clips: &[ClipId],
        clip_arena: &ClipArena,
    ) -> Result<(), DocsightError> {
        if !fill_alpha.is_finite() || fill_alpha <= 0.0 || image.width == 0 || image.height == 0 {
            return Ok(());
        }
        let clamped_fill_alpha = fill_alpha.clamp(0.0, 1.0);
        let det =
            f64::from(matrix.a) * f64::from(matrix.d) - f64::from(matrix.b) * f64::from(matrix.c);
        if det.abs() <= 1e-6 || !det.is_finite() {
            return Ok(());
        }
        let px0 = self.pixel_floor_x(bbox.x0).max(0);
        let py0 = self.pixel_floor_y(bbox.y0).max(self.band_y0);
        let px1 = self.pixel_ceil_x(bbox.x1).min(self.width as i32);
        let py1 = self.pixel_ceil_y(bbox.y1).min(self.band_y1());
        if px0 >= px1 || py0 >= py1 {
            return Ok(());
        }
        let (u0, v0) = device_point_to_image_uv(
            0.0,
            0.0,
            self.scale,
            self.offset_x,
            self.offset_y,
            page_transform,
            matrix,
            det,
        );
        let (ux, vx) = device_point_to_image_uv(
            1.0,
            0.0,
            self.scale,
            self.offset_x,
            self.offset_y,
            page_transform,
            matrix,
            det,
        );
        let (uy, vy) = device_point_to_image_uv(
            0.0,
            1.0,
            self.scale,
            self.offset_x,
            self.offset_y,
            page_transform,
            matrix,
            det,
        );
        let footprint_x = ((ux - u0).abs() + (uy - u0).abs()) * f64::from(image.width);
        let footprint_y = ((vx - v0).abs() + (vy - v0).abs()) * f64::from(image.height);
        let axis_aligned_downscale = page_transform.rotation == 0
            && matrix.b == 0.0
            && matrix.c == 0.0
            && matrix.a != 0.0
            && matrix.d != 0.0
            && (footprint_x > 1.0 + 1e-6 || footprint_y > 1.0 + 1e-6);
        let mut tile_y0 = py0;
        while tile_y0 < py1 {
            let tile_y1 = (tile_y0 + TILE_SIZE).min(py1);
            let mut tile_x0 = px0;
            while tile_x0 < px1 {
                let tile_x1 = (tile_x0 + TILE_SIZE).min(px1);
                if axis_aligned_downscale {
                    self.draw_image_tile_box(
                        image,
                        matrix,
                        page_transform,
                        clamped_fill_alpha,
                        blend_mode,
                        mask,
                        clips,
                        clip_arena,
                        footprint_x > 1.0 + 1e-6,
                        footprint_y > 1.0 + 1e-6,
                        tile_x0,
                        tile_y0,
                        tile_x1,
                        tile_y1,
                    );
                } else {
                    self.draw_image_tile_sampled(
                        image,
                        matrix,
                        det,
                        page_transform,
                        clamped_fill_alpha,
                        blend_mode,
                        mask,
                        clips,
                        clip_arena,
                        footprint_x,
                        footprint_y,
                        tile_x0,
                        tile_y0,
                        tile_x1,
                        tile_y1,
                    );
                }
                tile_x0 = tile_x1;
            }
            tile_y0 = tile_y1;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_image_tile_box(
        &mut self,
        image: &docsight_core::DecodedImage,
        matrix: Matrix,
        page_transform: PageTransform,
        clamped_fill_alpha: f32,
        blend_mode: BlendMode,
        mask: Option<&[u8]>,
        clips: &[ClipId],
        clip_arena: &ClipArena,
        downscale_x: bool,
        downscale_y: bool,
        tile_x0: i32,
        tile_y0: i32,
        tile_x1: i32,
        tile_y1: i32,
    ) {
        let img_w = f64::from(image.width);
        let img_h = f64::from(image.height);
        let inv_a = 1.0 / f64::from(matrix.a);
        let inv_d = 1.0 / f64::from(matrix.d);
        let inv_scale = 1.0 / f64::from(self.scale);
        let offset_x = f64::from(self.offset_x);
        let offset_y = f64::from(self.offset_y);
        let matrix_e = f64::from(matrix.e);
        let matrix_f = f64::from(matrix.f);
        let ch = self.channels;
        let fast = ch == 3 && blend_mode == BlendMode::Normal && mask.is_none();
        for py in tile_y0..tile_y1 {
            let (_, top_pdf_y) = public_to_pdf_f64(
                page_transform,
                offset_x,
                f64::from(py) * inv_scale + offset_y,
            );
            let (_, bot_pdf_y) = public_to_pdf_f64(
                page_transform,
                offset_x,
                f64::from(py + 1) * inv_scale + offset_y,
            );
            let v_a = (top_pdf_y - matrix_f) * inv_d;
            let v_b = (bot_pdf_y - matrix_f) * inv_d;
            let sy_lo = (1.0 - v_a.max(v_b)).clamp(0.0, 1.0);
            let sy_hi = (1.0 - v_a.min(v_b)).clamp(0.0, 1.0);
            if sy_hi <= sy_lo {
                continue;
            }
            let fy0 = quantize_box_edge_q16(sy_lo * img_h, image.height);
            let fy1 = quantize_box_edge_q16(sy_hi * img_h, image.height);
            if downscale_y && fy1 <= fy0 {
                continue;
            }
            let (by0, by1, bwy) = if downscale_y {
                (0, 0, 0)
            } else {
                let v_mid = 0.5 * (v_a + v_b);
                if !(0.0..=1.0).contains(&v_mid) {
                    continue;
                }
                bilinear_q16_axis((1.0 - v_mid) * img_h - 0.5, image.height)
            };
            let row_base = (py - self.band_y0) as usize * self.width as usize;
            for px in tile_x0..tile_x1 {
                if !clips.is_empty() {
                    let page_point = sample_point_values(
                        px,
                        py,
                        0.5,
                        0.5,
                        self.scale,
                        self.offset_x,
                        self.offset_y,
                    );
                    if !all_clips_contain(clips, clip_arena, page_point) {
                        continue;
                    }
                }
                let (left_pdf_x, _) = public_to_pdf_f64(
                    page_transform,
                    f64::from(px) * inv_scale + offset_x,
                    offset_y,
                );
                let (right_pdf_x, _) = public_to_pdf_f64(
                    page_transform,
                    f64::from(px + 1) * inv_scale + offset_x,
                    offset_y,
                );
                let u_a = (left_pdf_x - matrix_e) * inv_a;
                let u_b = (right_pdf_x - matrix_e) * inv_a;
                let sx_lo = u_a.min(u_b).clamp(0.0, 1.0);
                let sx_hi = u_a.max(u_b).clamp(0.0, 1.0);
                if sx_hi <= sx_lo {
                    continue;
                }
                let sample = match (downscale_x, downscale_y) {
                    (true, true) => {
                        let fx0 = quantize_box_edge_q16(sx_lo * img_w, image.width);
                        let fx1 = quantize_box_edge_q16(sx_hi * img_w, image.width);
                        if fx1 <= fx0 {
                            continue;
                        }
                        area_box_sample_q16_rgba(image, fx0, fx1, fy0, fy1)
                    }
                    (false, true) => {
                        let u_mid = 0.5 * (u_a + u_b);
                        if !(0.0..=1.0).contains(&u_mid) {
                            continue;
                        }
                        let (bx0, bx1, bwx) = bilinear_q16_axis(u_mid * img_w - 0.5, image.width);
                        bilinear_x_box_y_q16_rgba(image, bx0, bx1, bwx, fy0, fy1)
                    }
                    (true, false) => {
                        let fx0 = quantize_box_edge_q16(sx_lo * img_w, image.width);
                        let fx1 = quantize_box_edge_q16(sx_hi * img_w, image.width);
                        if fx1 <= fx0 {
                            continue;
                        }
                        box_x_bilinear_y_q16_rgba(image, fx0, fx1, by0, by1, bwy)
                    }
                    (false, false) => {
                        let u_mid = 0.5 * (u_a + u_b);
                        if !(0.0..=1.0).contains(&u_mid) {
                            continue;
                        }
                        let (bx0, bx1, bwx) = bilinear_q16_axis(u_mid * img_w - 0.5, image.width);
                        bilinear_sample_q16_rgba(image, bx0, bx1, bwx, by0, by1, bwy)
                    }
                };
                let index = (row_base + px as usize) * ch;
                if fast {
                    let alpha = (f32::from(sample[3]) * clamped_fill_alpha * (256.0 / 255.0))
                        .round()
                        .clamp(0.0, 256.0) as u16;
                    if alpha == 0 {
                        continue;
                    }
                    let inv = 256_u16 - alpha;
                    if let Some(slot) = self.pixels.get_mut(index..index + 3) {
                        slot[0] = ((u16::from(sample[0]) * alpha + u16::from(slot[0]) * inv + 128)
                            >> 8) as u8;
                        slot[1] = ((u16::from(sample[1]) * alpha + u16::from(slot[1]) * inv + 128)
                            >> 8) as u8;
                        slot[2] = ((u16::from(sample[2]) * alpha + u16::from(slot[2]) * inv + 128)
                            >> 8) as u8;
                    }
                } else {
                    let mask_a = mask_alpha_at(mask, row_base + px as usize);
                    let src_a = (f32::from(sample[3]) / 255.0) * clamped_fill_alpha * mask_a;
                    if let Some(slot) = self.pixels.get_mut(index..index + ch) {
                        composite_pixel(slot, [sample[0], sample[1], sample[2]], src_a, blend_mode);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_image_tile_sampled(
        &mut self,
        image: &docsight_core::DecodedImage,
        matrix: Matrix,
        det: f64,
        page_transform: PageTransform,
        clamped_fill_alpha: f32,
        blend_mode: BlendMode,
        mask: Option<&[u8]>,
        clips: &[ClipId],
        clip_arena: &ClipArena,
        footprint_x: f64,
        footprint_y: f64,
        tile_x0: i32,
        tile_y0: i32,
        tile_x1: i32,
        tile_y1: i32,
    ) {
        let ch = self.channels;
        let fast = ch == 3 && blend_mode == BlendMode::Normal && mask.is_none();
        let img_w = f64::from(image.width);
        let img_h = f64::from(image.height);
        let downscale_x = footprint_x > 1.0 + 1e-6;
        let downscale_y = footprint_y > 1.0 + 1e-6;
        let half_fx = footprint_x * 0.5;
        let half_fy = footprint_y * 0.5;
        for py in tile_y0..tile_y1 {
            let row_base = (py - self.band_y0) as usize * self.width as usize;
            for px in tile_x0..tile_x1 {
                if !clips.is_empty() {
                    let page_point = sample_point_values(
                        px,
                        py,
                        0.5,
                        0.5,
                        self.scale,
                        self.offset_x,
                        self.offset_y,
                    );
                    if !all_clips_contain(clips, clip_arena, page_point) {
                        continue;
                    }
                }
                let (u, v) = device_point_to_image_uv(
                    f64::from(px) + 0.5,
                    f64::from(py) + 0.5,
                    self.scale,
                    self.offset_x,
                    self.offset_y,
                    page_transform,
                    matrix,
                    det,
                );
                if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
                    continue;
                }
                let cx = u * img_w;
                let cy = (1.0 - v) * img_h;
                let sample = match (downscale_x, downscale_y) {
                    (false, false) => {
                        let (x0, x1, wx) = bilinear_q16_axis(cx - 0.5, image.width);
                        let (y0, y1, wy) = bilinear_q16_axis(cy - 0.5, image.height);
                        bilinear_sample_q16_rgba(image, x0, x1, wx, y0, y1, wy)
                    }
                    (true, true) => {
                        let fx0 =
                            quantize_box_edge_q16((cx - half_fx).clamp(0.0, img_w), image.width);
                        let fx1 =
                            quantize_box_edge_q16((cx + half_fx).clamp(0.0, img_w), image.width);
                        let fy0 =
                            quantize_box_edge_q16((cy - half_fy).clamp(0.0, img_h), image.height);
                        let fy1 =
                            quantize_box_edge_q16((cy + half_fy).clamp(0.0, img_h), image.height);
                        if fx1 <= fx0 || fy1 <= fy0 {
                            continue;
                        }
                        area_box_sample_q16_rgba(image, fx0, fx1, fy0, fy1)
                    }
                    (false, true) => {
                        let (x0, x1, wx) = bilinear_q16_axis(cx - 0.5, image.width);
                        let fy0 =
                            quantize_box_edge_q16((cy - half_fy).clamp(0.0, img_h), image.height);
                        let fy1 =
                            quantize_box_edge_q16((cy + half_fy).clamp(0.0, img_h), image.height);
                        if fy1 <= fy0 {
                            continue;
                        }
                        bilinear_x_box_y_q16_rgba(image, x0, x1, wx, fy0, fy1)
                    }
                    (true, false) => {
                        let fx0 =
                            quantize_box_edge_q16((cx - half_fx).clamp(0.0, img_w), image.width);
                        let fx1 =
                            quantize_box_edge_q16((cx + half_fx).clamp(0.0, img_w), image.width);
                        if fx1 <= fx0 {
                            continue;
                        }
                        let (y0, y1, wy) = bilinear_q16_axis(cy - 0.5, image.height);
                        box_x_bilinear_y_q16_rgba(image, fx0, fx1, y0, y1, wy)
                    }
                };
                let index = (row_base + px as usize) * ch;
                if fast {
                    let alpha = (f32::from(sample[3]) * clamped_fill_alpha * (256.0 / 255.0))
                        .round()
                        .clamp(0.0, 256.0) as u16;
                    if alpha == 0 {
                        continue;
                    }
                    let inv = 256_u16 - alpha;
                    if let Some(slot) = self.pixels.get_mut(index..index + 3) {
                        slot[0] = ((u16::from(sample[0]) * alpha + u16::from(slot[0]) * inv + 128)
                            >> 8) as u8;
                        slot[1] = ((u16::from(sample[1]) * alpha + u16::from(slot[1]) * inv + 128)
                            >> 8) as u8;
                        slot[2] = ((u16::from(sample[2]) * alpha + u16::from(slot[2]) * inv + 128)
                            >> 8) as u8;
                    }
                } else {
                    let mask_a = mask_alpha_at(mask, row_base + px as usize);
                    let src_a = (f32::from(sample[3]) / 255.0) * clamped_fill_alpha * mask_a;
                    if let Some(slot) = self.pixels.get_mut(index..index + ch) {
                        composite_pixel(slot, [sample[0], sample[1], sample[2]], src_a, blend_mode);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_shading(
        &mut self,
        spec: &ShadingSpec,
        ctm: Matrix,
        page_transform: PageTransform,
        fill_alpha: f32,
        blend_mode: BlendMode,
        mask: Option<&[u8]>,
        clips: &[ClipId],
        clip_arena: &ClipArena,
    ) -> Result<(), DocsightError> {
        if !fill_alpha.is_finite() || fill_alpha <= 0.0 {
            return Ok(());
        }
        let clamped_alpha = fill_alpha.clamp(0.0, 1.0);
        let Some(inv_ctm) = invert_matrix_f64(ctm) else {
            return Ok(());
        };
        let (x0, y0, x1, y1) = if let Some([bx0, by0, bx1, by1]) = spec.bbox {
            let corners = [
                page_transform.pdf_to_public(ctm.transform(bx0 as f32, by0 as f32)),
                page_transform.pdf_to_public(ctm.transform(bx1 as f32, by0 as f32)),
                page_transform.pdf_to_public(ctm.transform(bx0 as f32, by1 as f32)),
                page_transform.pdf_to_public(ctm.transform(bx1 as f32, by1 as f32)),
            ];
            let min_x = corners.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
            let min_y = corners.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
            let max_x = corners
                .iter()
                .map(|p| p.x)
                .fold(f32::NEG_INFINITY, f32::max);
            let max_y = corners
                .iter()
                .map(|p| p.y)
                .fold(f32::NEG_INFINITY, f32::max);
            (
                self.pixel_floor_x(min_x).max(0),
                self.pixel_floor_y(min_y).max(self.band_y0),
                self.pixel_ceil_x(max_x).min(self.width as i32),
                self.pixel_ceil_y(max_y).min(self.band_y1()),
            )
        } else {
            (0, self.band_y0, self.width as i32, self.band_y1())
        };
        if x1 <= x0 || y1 <= y0 {
            return Ok(());
        }
        let ch = self.channels;
        let has_clips = !clips.is_empty();
        let mut fn_scratch = Vec::new();
        let mut fn_out = Vec::new();
        for py in y0..y1 {
            let row_base = (py - self.band_y0) as usize * self.width as usize;
            for px in x0..x1 {
                let page_pt =
                    sample_point_values(px, py, 0.5, 0.5, self.scale, self.offset_x, self.offset_y);
                if has_clips && !all_clips_contain(clips, clip_arena, page_pt) {
                    continue;
                }
                let pdf_pt = page_transform.public_to_pdf(page_pt);
                let sx = f64::from(pdf_pt.x) * inv_ctm[0]
                    + f64::from(pdf_pt.y) * inv_ctm[2]
                    + inv_ctm[4];
                let sy = f64::from(pdf_pt.x) * inv_ctm[1]
                    + f64::from(pdf_pt.y) * inv_ctm[3]
                    + inv_ctm[5];
                if !sx.is_finite() || !sy.is_finite() {
                    continue;
                }
                if let Some([bx0, by0, bx1, by1]) = spec.bbox
                    && (sx < bx0 || sx > bx1 || sy < by0 || sy > by1)
                {
                    continue;
                }
                let mask_a = mask_alpha_at(mask, row_base + px as usize);
                let src_a = clamped_alpha * mask_a;
                if src_a <= 0.0 {
                    continue;
                }
                let Some(rgba) =
                    eval_shading_rgba(spec, sx, sy, false, &mut fn_scratch, &mut fn_out)?
                else {
                    continue;
                };
                if rgba[3] == 0 {
                    continue;
                }
                let rgb = [rgba[0], rgba[1], rgba[2]];
                let final_alpha = src_a * (f32::from(rgba[3]) / 255.0);
                let index = (row_base + px as usize) * ch;
                if let Some(slot) = self.pixels.get_mut(index..index + ch) {
                    composite_pixel(slot, rgb, final_alpha, blend_mode);
                }
            }
        }
        Ok(())
    }

    fn draw_text(
        &mut self,
        run: &TextRun,
        clip_arena: &ClipArena,
        outline_arena: &OutlineArena,
        mask: Option<&[u8]>,
        fill_pattern: Option<&PatternSampler<'_>>,
        stroke_pattern: Option<&PatternSampler<'_>>,
    ) -> Result<(), DocsightError> {
        if matches!(run.render_mode, 3 | 7) || run.type3_rendered {
            return Ok(());
        }
        let fill = matches!(run.render_mode, 0 | 2 | 4 | 6);
        let stroke = matches!(run.render_mode, 1 | 2 | 5 | 6);
        let fill_paint = argb_paint(run.argb);
        let stroke_paint = argb_paint(run.stroke_argb);
        if !run.glyphs.is_empty() {
            let mut pad = run.font_size.max(0.0);
            if stroke {
                let stroke_pad = self.stroke_half_width(&run.stroke_style)
                    * run.stroke_style.miter_limit.max(1.5)
                    + 1.0 / self.scale;
                pad = pad.max(stroke_pad);
            }
            if !self.rect_visible(
                run.bbox.x0 - pad,
                run.bbox.y0 - pad,
                run.bbox.x1 + pad,
                run.bbox.y1 + pad,
            ) {
                self.culled_commands += 1;
                return Ok(());
            }
            return self.draw_outline_text(
                run,
                fill,
                stroke,
                fill_paint,
                stroke_paint,
                mask,
                fill_pattern,
                stroke_pattern,
                clip_arena,
                outline_arena,
            );
        }
        let visible = run.text.chars().any(|character| {
            !character.is_whitespace()
                && character != '\u{200b}'
                && !docsight_core::is_combining_mark(character)
        });
        if !visible {
            return Ok(());
        }
        Err(DocsightError::UnsupportedFeature {
            feature: format!(
                "PDF text rasterization without glyph outlines for font {:?}",
                run.font_name
            ),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_outline_text(
        &mut self,
        run: &TextRun,
        fill: bool,
        stroke: bool,
        fill_paint: Paint,
        stroke_paint: Paint,
        mask: Option<&[u8]>,
        fill_pattern: Option<&PatternSampler<'_>>,
        stroke_pattern: Option<&PatternSampler<'_>>,
        clip_arena: &ClipArena,
        outline_arena: &OutlineArena,
    ) -> Result<(), DocsightError> {
        let units_per_em = run
            .glyphs
            .first()
            .ok_or_else(|| DocsightError::MalformedDocument {
                message: "PDF outline text has no glyphs".to_owned(),
            })?
            .units_per_em;
        if !units_per_em.is_finite() || units_per_em <= 0.0 {
            return Err(DocsightError::MalformedDocument {
                message: "PDF outline font has invalid units per em".to_owned(),
            });
        }
        let nominal_scale = run.font_size / units_per_em;
        let advance = run
            .glyphs
            .iter()
            .map(|glyph| glyph.advance * nominal_scale)
            .sum::<f32>();
        if !advance.is_finite() || advance <= 0.0 {
            return Err(DocsightError::UnsupportedFeature {
                feature: "PDF outline text without a positive finite glyph advance".to_owned(),
            });
        }
        let span_len = if matches!(run.rotation, 90 | 270) {
            run.bbox.height()
        } else {
            run.bbox.width()
        };
        let horizontal_scale = span_len / advance;
        let direction = if run.mirrored_x { -1.0 } else { 1.0 };
        let use_glyph_cache = self.channels == 3
            && run.blend_mode == BlendMode::Normal
            && mask.is_none()
            && fill_pattern.is_none()
            && fill
            && !stroke
            && run.render_mode == 0
            && !run.mirrored_x
            && run.rotation == 0
            && run.clips.is_empty();
        let max_glyph_bitmap_bytes = usize::try_from(self.width)
            .ok()
            .and_then(|w| w.checked_mul(self.band_h as usize))
            .unwrap_or(0)
            .min(
                self.glyph_cache
                    .max_bytes()
                    .saturating_sub(std::mem::size_of::<GlyphBitmap>()),
            );
        let (mut cursor_x, mut cursor_y) = if run.rotation == 0 {
            (
                if run.mirrored_x {
                    run.bbox.x1
                } else {
                    run.bbox.x0
                },
                run.baseline_y,
            )
        } else {
            (run.baseline_x, run.baseline_y)
        };
        let scale_x_pt = nominal_scale * horizontal_scale * direction;
        let paint_alpha_256 = (fill_paint.alpha.clamp(0.0, 1.0) * 256.0).round() as u16;
        for glyph_ref in &run.glyphs {
            let glyph = outline_arena.get(glyph_ref.outline).ok_or_else(|| {
                DocsightError::BackendFailure {
                    backend: "docsight-pdf".to_owned(),
                    message: "glyph outline reference was missing from page arena".to_owned(),
                }
            })?;
            if use_glyph_cache {
                let gx = (cursor_x - self.offset_x) * self.scale;
                let gy = (run.baseline_y - self.offset_y) * self.scale;
                let gx64 = f64::from(gx);
                let gy64 = f64::from(gy);
                if gx64.is_finite()
                    && gy64.is_finite()
                    && gx64 >= f64::from(i32::MIN)
                    && gx64 < f64::from(i32::MAX)
                    && gy64 >= f64::from(i32::MIN)
                    && gy64 < f64::from(i32::MAX)
                {
                    let mut ix = gx64.floor() as i32;
                    let mut iy = gy64.floor() as i32;
                    let mut sub_x = ((gx - ix as f32) * 4.0).round() as u8;
                    let mut sub_y = ((gy - iy as f32) * 4.0).round() as u8;
                    if sub_x >= 4 {
                        ix = ix.saturating_add(1);
                        sub_x = 0;
                    }
                    if sub_y >= 4 {
                        iy = iy.saturating_add(1);
                        sub_y = 0;
                    }
                    let scale_x_px = scale_x_pt * self.scale;
                    let scale_y_px = nominal_scale * self.scale;
                    let key = GlyphCacheKey {
                        outline: glyph_ref.outline,
                        scale_x_bits: scale_x_px.to_bits(),
                        scale_y_bits: scale_y_px.to_bits(),
                        sub_x,
                        sub_y,
                    };
                    if let Some(bitmap) = self.glyph_cache.get(&key) {
                        blit_glyph_bitmap(
                            &mut self.pixels,
                            self.width,
                            self.band_y0,
                            self.band_h,
                            ix.saturating_add(bitmap.left),
                            iy.saturating_add(bitmap.top),
                            bitmap,
                            fill_paint.color,
                            paint_alpha_256,
                            &mut self.fill_scratch.alpha_row,
                        );
                        cursor_x += glyph_ref.advance * scale_x_pt;
                        continue;
                    }
                    if let Some(bitmap) = rasterize_glyph_bitmap(
                        glyph,
                        sub_x as f32 * 0.25,
                        sub_y as f32 * 0.25,
                        scale_x_px,
                        scale_y_px,
                        max_glyph_bitmap_bytes,
                        &mut self.fill_scratch,
                    ) {
                        blit_glyph_bitmap(
                            &mut self.pixels,
                            self.width,
                            self.band_y0,
                            self.band_h,
                            ix.saturating_add(bitmap.left),
                            iy.saturating_add(bitmap.top),
                            &bitmap,
                            fill_paint.color,
                            paint_alpha_256,
                            &mut self.fill_scratch.alpha_row,
                        );
                        self.glyph_cache.insert(key, bitmap);
                        cursor_x += glyph_ref.advance * scale_x_pt;
                        continue;
                    }
                }
            }
            let mut contours = std::mem::take(&mut self.fill_scratch.contours);
            let mut pool = std::mem::take(&mut self.fill_scratch.contour_pool);
            if run.rotation == 0 {
                fill_glyph_contours(
                    glyph,
                    cursor_x,
                    run.baseline_y,
                    scale_x_pt,
                    nominal_scale,
                    &mut contours,
                    &mut pool,
                );
            } else {
                fill_glyph_contours_rotated(
                    glyph,
                    Point {
                        x: cursor_x,
                        y: cursor_y,
                    },
                    scale_x_pt,
                    nominal_scale,
                    run.rotation,
                    &mut contours,
                    &mut pool,
                );
            }
            self.fill_scratch.contour_pool = pool;
            if stroke {
                for contour in &contours {
                    if contour.is_empty() {
                        continue;
                    }
                    let mut path = std::mem::take(&mut self.fill_scratch.stroke_path);
                    path.clear();
                    path.reserve(contour.len() + 1);
                    path.push(PathSegment::Move(contour[0]));
                    path.extend(contour.iter().skip(1).copied().map(PathSegment::Line));
                    path.push(PathSegment::Close);
                    let result = self.stroke_path(
                        &path,
                        stroke_paint,
                        &run.stroke_style,
                        run.blend_mode,
                        mask,
                        stroke_pattern,
                        &run.clips,
                        clip_arena,
                    );
                    self.fill_scratch.stroke_path = path;
                    if let Err(error) = result {
                        self.fill_scratch.contours = contours;
                        return Err(error);
                    }
                }
            }
            if fill {
                let fill_res = self.fill_polygons(
                    &contours,
                    fill_paint,
                    false,
                    run.blend_mode,
                    mask,
                    fill_pattern,
                    &run.clips,
                    clip_arena,
                );
                if let Err(error) = fill_res {
                    self.fill_scratch.contours = contours;
                    return Err(error);
                }
            }
            self.fill_scratch.contours = contours;
            match run.rotation {
                90 => cursor_y += glyph_ref.advance * scale_x_pt,
                180 => cursor_x -= glyph_ref.advance * scale_x_pt,
                270 => cursor_y -= glyph_ref.advance * scale_x_pt,
                _ => cursor_x += glyph_ref.advance * scale_x_pt,
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_path(
        &mut self,
        path: &[PathSegment],
        paint: Paint,
        even_odd: bool,
        blend_mode: BlendMode,
        mask: Option<&[u8]>,
        tile: Option<&PatternSampler<'_>>,
        clips: &[ClipId],
        clip_arena: &ClipArena,
    ) -> Result<(), DocsightError> {
        let mut subpaths = std::mem::take(&mut self.stroke_scratch.subpaths);
        let mut point_pool = std::mem::take(&mut self.stroke_scratch.point_pool);
        recycle_point_vecs(&mut subpaths, &mut point_pool);
        let flattened =
            flatten_subpaths_into(path, 0.25 / self.scale, &mut subpaths, &mut point_pool);
        if let Err(error) = flattened {
            recycle_point_vecs(&mut subpaths, &mut point_pool);
            self.stroke_scratch.subpaths = subpaths;
            self.stroke_scratch.point_pool = point_pool;
            return Err(error);
        }
        let mut polygons = std::mem::take(&mut self.fill_scratch.contours);
        for mut polygon in subpaths.drain(..) {
            if polygon.len() < 3 {
                polygon.clear();
                point_pool.push(polygon);
                continue;
            }
            if polygon.first() != polygon.last()
                && let Some(first) = polygon.first().copied()
            {
                polygon.push(first);
            }
            polygons.push(polygon);
        }
        self.stroke_scratch.subpaths = subpaths;
        self.stroke_scratch.point_pool = point_pool;
        let fill_res = if !polygons.is_empty() {
            self.fill_polygons(
                &polygons, paint, even_odd, blend_mode, mask, tile, clips, clip_arena,
            )
        } else {
            Ok(())
        };
        recycle_point_vecs(&mut polygons, &mut self.stroke_scratch.point_pool);
        self.fill_scratch.contours = polygons;
        fill_res
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_path(
        &mut self,
        path: &[PathSegment],
        paint: Paint,
        style: &StrokeStyle,
        blend_mode: BlendMode,
        mask: Option<&[u8]>,
        tile: Option<&PatternSampler<'_>>,
        clips: &[ClipId],
        clip_arena: &ClipArena,
    ) -> Result<(), DocsightError> {
        let mut subpaths = std::mem::take(&mut self.stroke_scratch.subpaths);
        let mut point_pool = std::mem::take(&mut self.stroke_scratch.point_pool);
        recycle_point_vecs(&mut subpaths, &mut point_pool);
        let flattened =
            flatten_subpaths_into(path, 0.25 / self.scale, &mut subpaths, &mut point_pool);
        if let Err(error) = flattened {
            recycle_point_vecs(&mut subpaths, &mut point_pool);
            self.stroke_scratch.subpaths = subpaths;
            self.stroke_scratch.point_pool = point_pool;
            return Err(error);
        }
        let stroke_res = if style.dash.is_empty() {
            let piece_refs: Vec<StrokePieceRef<'_>> = subpaths
                .iter()
                .filter(|points| points.len() >= 2)
                .map(|points| StrokePieceRef {
                    points: points.as_slice(),
                    closed: points.first() == points.last(),
                })
                .collect();
            self.stroke_pieces_refs(
                &piece_refs,
                paint,
                style,
                blend_mode,
                mask,
                tile,
                clips,
                clip_arena,
            )
        } else {
            let mut pieces = std::mem::take(&mut self.stroke_scratch.pieces);
            for mut piece in pieces.drain(..) {
                piece.points.clear();
                point_pool.push(piece.points);
            }
            let mut dash_effective = std::mem::take(&mut self.stroke_scratch.dash_effective);
            for points in &subpaths {
                dashed_pieces_into(
                    points,
                    &style.dash,
                    style.dash_phase,
                    &mut dash_effective,
                    &mut point_pool,
                    &mut pieces,
                );
            }
            self.stroke_scratch.dash_effective = dash_effective;
            let piece_refs: Vec<StrokePieceRef<'_>> = pieces
                .iter()
                .map(|piece| StrokePieceRef {
                    points: piece.points.as_slice(),
                    closed: piece.closed,
                })
                .collect();
            let res = self.stroke_pieces_refs(
                &piece_refs,
                paint,
                style,
                blend_mode,
                mask,
                tile,
                clips,
                clip_arena,
            );
            for mut piece in pieces.drain(..) {
                piece.points.clear();
                point_pool.push(piece.points);
            }
            self.stroke_scratch.pieces = pieces;
            res
        };
        recycle_point_vecs(&mut subpaths, &mut point_pool);
        self.stroke_scratch.subpaths = subpaths;
        self.stroke_scratch.point_pool = point_pool;
        stroke_res
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_polygons(
        &mut self,
        polygons: &[Vec<Point>],
        paint: Paint,
        even_odd: bool,
        blend_mode: BlendMode,
        mask: Option<&[u8]>,
        tile: Option<&PatternSampler<'_>>,
        clips: &[ClipId],
        clip_arena: &ClipArena,
    ) -> Result<(), DocsightError> {
        if polygons.is_empty() || polygons.iter().all(|polygon| polygon.is_empty()) {
            return Ok(());
        }
        let resolved_clips = resolve_clips(clips, clip_arena);
        if matches!(resolved_clips, ResolvedClips::Empty) {
            return Ok(());
        }
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for point in polygons.iter().flatten() {
            min_x = min_x.min(point.x);
            min_y = min_y.min(point.y);
            max_x = max_x.max(point.x);
            max_y = max_y.max(point.y);
        }
        if let Some([cx0, cy0, cx1, cy1]) = resolved_clips.bounds() {
            min_x = min_x.max(cx0);
            min_y = min_y.max(cy0);
            max_x = max_x.min(cx1);
            max_y = max_y.min(cy1);
        }
        if !min_x.is_finite()
            || !min_y.is_finite()
            || !max_x.is_finite()
            || !max_y.is_finite()
            || min_x > max_x
            || min_y > max_y
        {
            return Ok(());
        }
        let x0 = self
            .pixel_floor_x(min_x)
            .saturating_sub(1)
            .clamp(0, self.width as i32);
        let y0 = self
            .pixel_floor_y(min_y)
            .saturating_sub(1)
            .clamp(self.band_y0, self.band_y1());
        let x1 = self
            .pixel_ceil_x(max_x)
            .saturating_add(1)
            .clamp(0, self.width as i32);
        let y1 = self
            .pixel_ceil_y(max_y)
            .saturating_add(1)
            .clamp(self.band_y0, self.band_y1());
        if x1 <= x0 || y1 <= y0 {
            return Ok(());
        }
        let mut pat_fn_scratch = Vec::new();
        let mut pat_fn_out = Vec::new();
        let raster_width = (x1 - x0) as usize;
        self.fill_scratch.edges.clear();
        for (ordinal, edge) in polygons
            .iter()
            .flat_map(|polygon| polygon.windows(2))
            .enumerate()
        {
            self.fill_scratch.edges.push(ScanEdge {
                start: edge[0],
                end: edge[1],
                min_y: edge[0].y.min(edge[1].y),
                max_y: edge[0].y.max(edge[1].y),
                ordinal,
            });
        }
        self.fill_scratch.edges.sort_by(|left, right| {
            left.min_y
                .total_cmp(&right.min_y)
                .then_with(|| left.ordinal.cmp(&right.ordinal))
        });
        self.fill_scratch.active_edges.clear();
        self.fill_scratch.next_edge = 0;
        self.fill_scratch.coverage.resize(raster_width, 0);
        let tile_row_cap = raster_width.min(TILE_SIZE as usize);
        self.fill_scratch.alpha_row.resize(tile_row_cap, 0);
        let scale = self.scale;
        let offset_x = self.offset_x;
        let offset_y = self.offset_y;
        let clamped_paint_alpha = paint.alpha.clamp(0.0, 1.0);
        let paint_alpha_256 = (clamped_paint_alpha * 256.0).round() as u16;
        let width_usize = self.width as usize;
        let ch = self.channels;
        let fast = ch == 3 && blend_mode == BlendMode::Normal && mask.is_none() && tile.is_none();
        let FillScratch {
            edges,
            active_edges,
            next_edge,
            crossings,
            spans,
            coverage,
            alpha_row,
            ..
        } = &mut self.fill_scratch;
        let mut tile_y0 = y0;
        while tile_y0 < y1 {
            let tile_y1 = (tile_y0 + TILE_SIZE).min(y1);
            for y in tile_y0..tile_y1 {
                coverage[..raster_width].fill(0);
                for sample_y in [0.125, 0.375, 0.625, 0.875] {
                    let scan_y = (y as f32 + sample_y) / scale + offset_y;
                    if let ResolvedClips::AxisRect([_, cy0, _, cy1]) = resolved_clips
                        && (scan_y < cy0 || scan_y >= cy1)
                    {
                        continue;
                    }
                    while *next_edge < edges.len()
                        && (edges[*next_edge].min_y.is_nan() || edges[*next_edge].min_y <= scan_y)
                    {
                        if !edges[*next_edge].min_y.is_nan() {
                            active_edges.push(*next_edge);
                        }
                        *next_edge += 1;
                    }
                    active_edges.retain(|index| edges[*index].max_y > scan_y);
                    scanline_spans_into(edges, active_edges, scan_y, even_odd, crossings, spans);
                    if spans.is_empty() {
                        continue;
                    }
                    match resolved_clips {
                        ResolvedClips::None => {
                            accumulate_spans_row(
                                spans,
                                None,
                                x0,
                                x1,
                                scale,
                                offset_x,
                                &mut coverage[..raster_width],
                            );
                        }
                        ResolvedClips::AxisRect([cx0, _, cx1, _]) => {
                            accumulate_spans_row(
                                spans,
                                Some((cx0, cx1)),
                                x0,
                                x1,
                                scale,
                                offset_x,
                                &mut coverage[..raster_width],
                            );
                        }
                        ResolvedClips::General { .. } => {
                            let x0_f = f64::from(x0);
                            let x1_f = f64::from(x1);
                            let scale_f = f64::from(scale);
                            let offset_f = f64::from(offset_x);
                            for &(s0, s1) in spans.iter() {
                                if s0.is_nan() || s1.is_nan() || s0 >= s1 {
                                    continue;
                                }
                                let mut px_start = (((f64::from(s0) - offset_f) * scale_f).floor()
                                    - 1.0)
                                    .clamp(x0_f, x1_f)
                                    as i32;
                                let mut px_end = (((f64::from(s1) - offset_f) * scale_f).ceil()
                                    + 1.0)
                                    .clamp(x0_f, x1_f)
                                    as i32;
                                while px_start > x0
                                    && ((px_start - 1) as f32 + 0.875) / scale + offset_x >= s0
                                {
                                    px_start -= 1;
                                }
                                while px_end < x1 && (px_end as f32 + 0.125) / scale + offset_x < s1
                                {
                                    px_end += 1;
                                }
                                for x in px_start..px_end {
                                    for sample_x in [0.125, 0.375, 0.625, 0.875] {
                                        let point = sample_point_values(
                                            x, y, sample_x, sample_y, scale, offset_x, offset_y,
                                        );
                                        if point.x >= s0
                                            && point.x < s1
                                            && all_clips_contain(clips, clip_arena, point)
                                        {
                                            let local_x = (x - x0) as usize;
                                            coverage[local_x] = coverage[local_x].saturating_add(1);
                                        }
                                    }
                                }
                            }
                        }
                        ResolvedClips::Empty => {}
                    }
                }
                let mask_row_base = (y - self.band_y0) as usize * width_usize;
                let row_offset = (mask_row_base + x0 as usize) * ch;
                if fast {
                    let mut local_x0 = 0_usize;
                    while local_x0 < raster_width {
                        let chunk_len = (raster_width - local_x0).min(TILE_SIZE as usize);
                        let mut any_nonzero = false;
                        for (dst, &count) in alpha_row[..chunk_len]
                            .iter_mut()
                            .zip(&coverage[local_x0..local_x0 + chunk_len])
                        {
                            if count == 0 {
                                *dst = 0;
                            } else {
                                *dst = (u16::from(count) * paint_alpha_256 + 8) >> 4;
                                any_nonzero = true;
                            }
                        }
                        if any_nonzero {
                            let start = row_offset + local_x0 * 3;
                            blend_row_u8(
                                &mut self.pixels[start..start + chunk_len * 3],
                                paint.color,
                                &alpha_row[..chunk_len],
                            );
                        }
                        local_x0 += chunk_len;
                    }
                } else {
                    for (local_x, &count) in coverage[..raster_width].iter().enumerate() {
                        if count == 0 {
                            continue;
                        }
                        let px = x0 + local_x as i32;
                        let mask_a = mask_alpha_at(mask, mask_row_base + px as usize);
                        if mask_a <= 0.0 {
                            continue;
                        }
                        let (rgb, pat_a) = match tile {
                            Some(t) => {
                                let page_pt =
                                    sample_point_values(px, y, 0.5, 0.5, scale, offset_x, offset_y);
                                let pdf_pt = t.page_transform().public_to_pdf(page_pt);
                                let rgba = t.sample_rgba(
                                    pdf_pt.x,
                                    pdf_pt.y,
                                    &mut pat_fn_scratch,
                                    &mut pat_fn_out,
                                )?;
                                ([rgba[0], rgba[1], rgba[2]], f32::from(rgba[3]) / 255.0)
                            }
                            None => ([paint.color.red, paint.color.green, paint.color.blue], 1.0),
                        };
                        let src_a =
                            (f32::from(count) / 16.0) * clamped_paint_alpha * mask_a * pat_a;
                        let start = row_offset + local_x * ch;
                        composite_pixel(
                            &mut self.pixels[start..start + ch],
                            rgb,
                            src_a,
                            blend_mode,
                        );
                    }
                }
            }
            tile_y0 = tile_y1;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_pieces_refs(
        &mut self,
        pieces: &[StrokePieceRef<'_>],
        paint: Paint,
        style: &StrokeStyle,
        blend_mode: BlendMode,
        mask: Option<&[u8]>,
        tile: Option<&PatternSampler<'_>>,
        clips: &[ClipId],
        clip_arena: &ClipArena,
    ) -> Result<(), DocsightError> {
        if pieces.is_empty() {
            return Ok(());
        }
        let resolved_clips = resolve_clips(clips, clip_arena);
        if matches!(resolved_clips, ResolvedClips::Empty) {
            return Ok(());
        }
        let half_width = self.stroke_half_width(style);
        let Some(mut area) = self.stroke_area_refs(pieces, half_width, style) else {
            return Ok(());
        };
        if let Some([cx0, cy0, cx1, cy1]) = resolved_clips.bounds() {
            area.x0 = area.x0.max(self.pixel_floor_x(cx0).saturating_sub(1));
            area.y0 = area.y0.max(self.pixel_floor_y(cy0).saturating_sub(1));
            area.x1 = area.x1.min(self.pixel_ceil_x(cx1).saturating_add(1));
            area.y1 = area.y1.min(self.pixel_ceil_y(cy1).saturating_add(1));
            if area.x1 <= area.x0 || area.y1 <= area.y0 {
                return Ok(());
            }
        }
        let mut pat_fn_scratch = Vec::new();
        let mut pat_fn_out = Vec::new();
        self.stroke_masks_into(pieces, &area, half_width, style);
        let area_width = (area.x1 - area.x0) as usize;
        let tile_row_cap = area_width.min(TILE_SIZE as usize);
        self.stroke_scratch.alpha_row.resize(tile_row_cap, 0);
        let clamped_paint_alpha = paint.alpha.clamp(0.0, 1.0);
        let paint_alpha_256 = (clamped_paint_alpha * 256.0).round() as u16;
        let width_usize = self.width as usize;
        let ch = self.channels;
        let fast = ch == 3 && blend_mode == BlendMode::Normal && mask.is_none() && tile.is_none();
        let scale = self.scale;
        let offset_x = self.offset_x;
        let offset_y = self.offset_y;
        let masks = &self.stroke_scratch.masks;
        let alpha_row = &mut self.stroke_scratch.alpha_row;
        let mut tile_y0 = area.y0;
        while tile_y0 < area.y1 {
            let tile_y1 = (tile_y0 + TILE_SIZE).min(area.y1);
            let mut tile_x0 = area.x0;
            while tile_x0 < area.x1 {
                let tile_x1 = (tile_x0 + TILE_SIZE).min(area.x1);
                let chunk_len = (tile_x1 - tile_x0) as usize;
                for y in tile_y0..tile_y1 {
                    let axis_row_mask = match resolved_clips {
                        ResolvedClips::AxisRect([_, cy0, _, cy1]) => {
                            let row_mask = axis_row_clip_mask(y, cy0, cy1, scale, offset_y);
                            if row_mask == 0 {
                                continue;
                            }
                            Some(row_mask)
                        }
                        _ => None,
                    };
                    let row_mask_base =
                        (y - area.y0) as usize * area_width + (tile_x0 - area.x0) as usize;
                    let band_row_base = (y - self.band_y0) as usize * width_usize;
                    if fast {
                        let mut any_nonzero = false;
                        for (offset, dst) in alpha_row[..chunk_len].iter_mut().enumerate() {
                            let sample_mask = masks[row_mask_base + offset];
                            if sample_mask == 0 {
                                *dst = 0;
                                continue;
                            }
                            let x = tile_x0 + offset as i32;
                            let covered = match resolved_clips {
                                ResolvedClips::None => sample_mask.count_ones() as u16,
                                ResolvedClips::AxisRect([cx0, _, cx1, _]) => {
                                    let row_mask = axis_row_mask.unwrap_or(0);
                                    let col_mask = axis_col_clip_mask(x, cx0, cx1, scale, offset_x);
                                    (sample_mask & row_mask & col_mask).count_ones() as u16
                                }
                                ResolvedClips::General { .. } => COVERAGE_SAMPLES
                                    .iter()
                                    .enumerate()
                                    .filter(|(bit, (sample_x, sample_y))| {
                                        sample_mask & (1 << bit) != 0
                                            && all_clips_contain(
                                                clips,
                                                clip_arena,
                                                sample_point_values(
                                                    x, y, *sample_x, *sample_y, scale, offset_x,
                                                    offset_y,
                                                ),
                                            )
                                    })
                                    .count()
                                    as u16,
                                ResolvedClips::Empty => 0,
                            };
                            if covered == 0 {
                                *dst = 0;
                            } else {
                                *dst = (covered * paint_alpha_256 + 8) >> 4;
                                any_nonzero = true;
                            }
                        }
                        if any_nonzero {
                            let start = (band_row_base + tile_x0 as usize) * 3;
                            blend_row_u8(
                                &mut self.pixels[start..start + chunk_len * 3],
                                paint.color,
                                &alpha_row[..chunk_len],
                            );
                        }
                    } else {
                        for offset in 0..chunk_len {
                            let sample_mask = masks[row_mask_base + offset];
                            if sample_mask == 0 {
                                continue;
                            }
                            let x = tile_x0 + offset as i32;
                            let covered = match resolved_clips {
                                ResolvedClips::None => sample_mask.count_ones() as u16,
                                ResolvedClips::AxisRect([cx0, _, cx1, _]) => {
                                    let row_mask = axis_row_mask.unwrap_or(0);
                                    let col_mask = axis_col_clip_mask(x, cx0, cx1, scale, offset_x);
                                    (sample_mask & row_mask & col_mask).count_ones() as u16
                                }
                                ResolvedClips::General { .. } => COVERAGE_SAMPLES
                                    .iter()
                                    .enumerate()
                                    .filter(|(bit, (sample_x, sample_y))| {
                                        sample_mask & (1 << bit) != 0
                                            && all_clips_contain(
                                                clips,
                                                clip_arena,
                                                sample_point_values(
                                                    x, y, *sample_x, *sample_y, scale, offset_x,
                                                    offset_y,
                                                ),
                                            )
                                    })
                                    .count()
                                    as u16,
                                ResolvedClips::Empty => 0,
                            };
                            if covered == 0 {
                                continue;
                            }
                            let mask_a = mask_alpha_at(mask, band_row_base + x as usize);
                            if mask_a <= 0.0 {
                                continue;
                            }
                            let (rgb, pat_a) = match tile {
                                Some(t) => {
                                    let page_pt = sample_point_values(
                                        x, y, 0.5, 0.5, scale, offset_x, offset_y,
                                    );
                                    let pdf_pt = t.page_transform().public_to_pdf(page_pt);
                                    let rgba = t.sample_rgba(
                                        pdf_pt.x,
                                        pdf_pt.y,
                                        &mut pat_fn_scratch,
                                        &mut pat_fn_out,
                                    )?;
                                    ([rgba[0], rgba[1], rgba[2]], f32::from(rgba[3]) / 255.0)
                                }
                                None => {
                                    ([paint.color.red, paint.color.green, paint.color.blue], 1.0)
                                }
                            };
                            let src_a =
                                (f32::from(covered) / 16.0) * clamped_paint_alpha * mask_a * pat_a;
                            let start = (band_row_base + x as usize) * ch;
                            composite_pixel(
                                &mut self.pixels[start..start + ch],
                                rgb,
                                src_a,
                                blend_mode,
                            );
                        }
                    }
                }
                tile_x0 = tile_x1;
            }
            tile_y0 = tile_y1;
        }
        Ok(())
    }

    fn stroke_half_width(&self, style: &StrokeStyle) -> f32 {
        if style.width == 0.0 {
            0.5 / self.scale
        } else {
            style.width / 2.0
        }
    }

    fn stroke_area_refs(
        &self,
        pieces: &[StrokePieceRef<'_>],
        half_width: f32,
        style: &StrokeStyle,
    ) -> Option<PixelArea> {
        let expansion = half_width * style.miter_limit.max(1.0) + 1.0 / self.scale;
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for point in pieces.iter().flat_map(|piece| piece.points.iter()) {
            min_x = min_x.min(point.x);
            min_y = min_y.min(point.y);
            max_x = max_x.max(point.x);
            max_y = max_y.max(point.y);
        }
        let area = PixelArea {
            x0: self.pixel_floor_x(min_x - expansion).max(0),
            y0: self.pixel_floor_y(min_y - expansion).max(self.band_y0),
            x1: self.pixel_ceil_x(max_x + expansion).min(self.width as i32),
            y1: self.pixel_ceil_y(max_y + expansion).min(self.band_y1()),
        };
        (area.x1 > area.x0 && area.y1 > area.y0).then_some(area)
    }

    fn stroke_masks_into(
        &mut self,
        pieces: &[StrokePieceRef<'_>],
        area: &PixelArea,
        half_width: f32,
        style: &StrokeStyle,
    ) {
        let area_len = area.len();
        self.stroke_scratch.masks.clear();
        self.stroke_scratch.masks.resize(area_len, 0);
        let scale = self.scale;
        let offset_x = self.offset_x;
        let offset_y = self.offset_y;
        let margin = 1.0 / scale;
        let strip_reach = half_width + margin;
        let round_reach = half_width + margin;
        let square_reach = half_width * 1.5 + margin;
        let masks = &mut self.stroke_scratch.masks;
        for piece in pieces {
            for pair in piece.points.windows(2) {
                mark_segment_strip_samples(
                    masks,
                    area,
                    pair[0],
                    pair[1],
                    half_width,
                    strip_reach,
                    scale,
                    offset_x,
                    offset_y,
                );
            }
            let vertices = if piece.closed && piece.points.len() > 2 {
                &piece.points[..piece.points.len() - 1]
            } else {
                piece.points
            };
            if piece.closed {
                for index in 0..vertices.len() {
                    let previous = vertices[(index + vertices.len() - 1) % vertices.len()];
                    let current = vertices[index];
                    let next = vertices[(index + 1) % vertices.len()];
                    mark_prepared_join(
                        masks, area, previous, current, next, half_width, style, margin, scale,
                        offset_x, offset_y,
                    );
                }
            } else {
                for window in vertices.windows(3) {
                    mark_prepared_join(
                        masks, area, window[0], window[1], window[2], half_width, style, margin,
                        scale, offset_x, offset_y,
                    );
                }
                if vertices.len() >= 2 && style.cap != LineCap::Butt {
                    let last = vertices.len() - 1;
                    for (endpoint, adjacent) in [
                        (vertices[0], vertices[1]),
                        (vertices[last], vertices[last - 1]),
                    ] {
                        match style.cap {
                            LineCap::Butt => {}
                            LineCap::Round => {
                                let bounds = PointBounds::around(&[endpoint], round_reach);
                                mark_samples_at(
                                    masks,
                                    area,
                                    bounds,
                                    scale,
                                    offset_x,
                                    offset_y,
                                    |point| distance(point, endpoint) <= half_width,
                                );
                            }
                            LineCap::Square => {
                                let direction = normalize(subtract(endpoint, adjacent));
                                let bounds = PointBounds::around(&[endpoint], square_reach);
                                mark_samples_at(
                                    masks,
                                    area,
                                    bounds,
                                    scale,
                                    offset_x,
                                    offset_y,
                                    |point| {
                                        let relative = subtract(point, endpoint);
                                        let along = dot(relative, direction);
                                        let perpendicular = cross(direction, relative).abs();
                                        (0.0..=half_width).contains(&along)
                                            && perpendicular <= half_width
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    fn pixel_floor_x(&self, value: f32) -> i32 {
        if !value.is_finite() {
            return 0;
        }
        ((value - self.offset_x) * self.scale).floor() as i32
    }

    fn pixel_floor_y(&self, value: f32) -> i32 {
        if !value.is_finite() {
            return 0;
        }
        ((value - self.offset_y) * self.scale).floor() as i32
    }

    fn pixel_ceil_x(&self, value: f32) -> i32 {
        if !value.is_finite() {
            return 0;
        }
        ((value - self.offset_x) * self.scale).ceil() as i32
    }

    fn pixel_ceil_y(&self, value: f32) -> i32 {
        if !value.is_finite() {
            return 0;
        }
        ((value - self.offset_y) * self.scale).ceil() as i32
    }
}

fn mask_alpha_at(mask: Option<&[u8]>, index: usize) -> f32 {
    match mask {
        Some(buf) => buf.get(index).copied().unwrap_or(0) as f32 / 255.0,
        None => 1.0,
    }
}

fn blend_channel(blend_mode: BlendMode, cb: f32, cs: f32) -> f32 {
    match blend_mode {
        BlendMode::Normal => cs,
        BlendMode::Multiply => cb * cs,
        BlendMode::Screen => cb + cs - cb * cs,
        BlendMode::Overlay => {
            if cb <= 0.5 {
                2.0 * cb * cs
            } else {
                1.0 - 2.0 * (1.0 - cb) * (1.0 - cs)
            }
        }
    }
}

fn composite_pixel(slot: &mut [u8], src_rgb: [u8; 3], src_alpha: f32, blend_mode: BlendMode) {
    let as_ = src_alpha.clamp(0.0, 1.0);
    if as_ <= 0.0 {
        return;
    }
    let sr = f32::from(src_rgb[0]) / 255.0;
    let sg = f32::from(src_rgb[1]) / 255.0;
    let sb = f32::from(src_rgb[2]) / 255.0;
    if slot.len() == 3 {
        let br = f32::from(slot[0]) / 255.0;
        let bg = f32::from(slot[1]) / 255.0;
        let bb = f32::from(slot[2]) / 255.0;
        let or = (1.0 - as_) * br + as_ * blend_channel(blend_mode, br, sr);
        let og = (1.0 - as_) * bg + as_ * blend_channel(blend_mode, bg, sg);
        let ob = (1.0 - as_) * bb + as_ * blend_channel(blend_mode, bb, sb);
        slot[0] = (or.clamp(0.0, 1.0) * 255.0).round() as u8;
        slot[1] = (og.clamp(0.0, 1.0) * 255.0).round() as u8;
        slot[2] = (ob.clamp(0.0, 1.0) * 255.0).round() as u8;
    } else if slot.len() == 4 {
        let ab = f32::from(slot[3]) / 255.0;
        let ar = as_ + ab * (1.0 - as_);
        if ar <= 1e-6 {
            return;
        }
        let br = f32::from(slot[0]) / 255.0;
        let bg = f32::from(slot[1]) / 255.0;
        let bb = f32::from(slot[2]) / 255.0;
        let or = ((1.0 - as_) * ab * br
            + (1.0 - ab) * as_ * sr
            + ab * as_ * blend_channel(blend_mode, br, sr))
            / ar;
        let og = ((1.0 - as_) * ab * bg
            + (1.0 - ab) * as_ * sg
            + ab * as_ * blend_channel(blend_mode, bg, sg))
            / ar;
        let ob = ((1.0 - as_) * ab * bb
            + (1.0 - ab) * as_ * sb
            + ab * as_ * blend_channel(blend_mode, bb, sb))
            / ar;
        slot[0] = (or.clamp(0.0, 1.0) * 255.0).round() as u8;
        slot[1] = (og.clamp(0.0, 1.0) * 255.0).round() as u8;
        slot[2] = (ob.clamp(0.0, 1.0) * 255.0).round() as u8;
        slot[3] = (ar.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
}

fn eval_shading_rgba(
    spec: &ShadingSpec,
    sx: f64,
    sy: f64,
    apply_background: bool,
    fn_scratch: &mut Vec<f32>,
    fn_out: &mut Vec<f32>,
) -> Result<Option<[u8; 4]>, DocsightError> {
    let background = |apply: bool| {
        if apply {
            spec.background.map(|bg| [bg.red, bg.green, bg.blue, 255])
        } else {
            None
        }
    };
    match spec.geometry {
        ShadingGeometry::FunctionBased { inv_matrix, domain } => {
            let dx = sx * inv_matrix[0] + sy * inv_matrix[2] + inv_matrix[4];
            let dy = sx * inv_matrix[1] + sy * inv_matrix[3] + inv_matrix[5];
            if !dx.is_finite()
                || !dy.is_finite()
                || dx < domain[0]
                || dx > domain[1]
                || dy < domain[2]
                || dy > domain[3]
            {
                return Ok(background(apply_background));
            }
            spec.function
                .eval_inputs(&[dx as f32, dy as f32], fn_scratch, fn_out)?;
            color_space_to_rgba(&spec.color_space, fn_out).map(Some)
        }
        ShadingGeometry::Axial { .. } | ShadingGeometry::Radial { .. } => {
            match eval_shading_t(spec, sx, sy) {
                Some(t) => {
                    spec.function.eval_inputs(&[t as f32], fn_scratch, fn_out)?;
                    color_space_to_rgba(&spec.color_space, fn_out).map(Some)
                }
                None => Ok(background(apply_background)),
            }
        }
    }
}

fn eval_shading_t(spec: &ShadingSpec, sx: f64, sy: f64) -> Option<f64> {
    let [t0, t1] = spec.domain;
    match spec.geometry {
        ShadingGeometry::FunctionBased { .. } => None,
        ShadingGeometry::Axial { x0, y0, x1, y1 } => {
            let dx = x1 - x0;
            let dy = y1 - y0;
            let len_sq = dx * dx + dy * dy;
            if !len_sq.is_finite() || len_sq <= 1e-18 {
                return None;
            }
            let x_prime = ((sx - x0) * dx + (sy - y0) * dy) / len_sq;
            if !x_prime.is_finite() {
                return None;
            }
            if x_prime < 0.0 {
                spec.extend[0].then_some(t0)
            } else if x_prime > 1.0 {
                spec.extend[1].then_some(t1)
            } else {
                Some(t0 + (t1 - t0) * x_prime)
            }
        }
        ShadingGeometry::Radial {
            x0,
            y0,
            r0,
            x1,
            y1,
            r1,
        } => {
            let dx = x1 - x0;
            let dy = y1 - y0;
            let dr = r1 - r0;
            let px = sx - x0;
            let py = sy - y0;
            let a = dx * dx + dy * dy - dr * dr;
            let b = -2.0 * (px * dx + py * dy + r0 * dr);
            let c = px * px + py * py - r0 * r0;
            let pick = |s: f64| -> Option<f64> {
                if !s.is_finite() || r0 + s * dr < -1e-9 {
                    return None;
                }
                if (0.0..=1.0).contains(&s)
                    || (s < 0.0 && spec.extend[0])
                    || (s > 1.0 && spec.extend[1])
                {
                    Some(s)
                } else {
                    None
                }
            };
            let best_s = if a.abs() <= 1e-12 {
                if b.abs() <= 1e-12 { None } else { pick(-c / b) }
            } else {
                let disc = b * b - 4.0 * a * c;
                if disc < -1e-12 || !disc.is_finite() {
                    None
                } else {
                    let sqrt_disc = disc.max(0.0).sqrt();
                    let s1 = (-b - sqrt_disc) / (2.0 * a);
                    let s2 = (-b + sqrt_disc) / (2.0 * a);
                    match (pick(s1), pick(s2)) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    }
                }
            }?;
            Some(t0 + (t1 - t0) * best_s.clamp(0.0, 1.0))
        }
    }
}

fn blend_row_u8(dst_rgb: &mut [u8], color: Color, alphas: &[u16]) {
    let red = u16::from(color.red);
    let green = u16::from(color.green);
    let blue = u16::from(color.blue);
    for (pixel, &alpha) in dst_rgb.chunks_exact_mut(3).zip(alphas.iter()) {
        let inv = 256_u16 - alpha;
        pixel[0] = ((red * alpha + u16::from(pixel[0]) * inv + 128) >> 8) as u8;
        pixel[1] = ((green * alpha + u16::from(pixel[1]) * inv + 128) >> 8) as u8;
        pixel[2] = ((blue * alpha + u16::from(pixel[2]) * inv + 128) >> 8) as u8;
    }
}

const IMAGE_Q16_SCALE: u64 = 65_536;

fn public_to_pdf_f64(transform: PageTransform, x: f64, y: f64) -> (f64, f64) {
    let width = f64::from(transform.scaled_width());
    let height = f64::from(transform.scaled_height());
    let (su, sv) = match transform.rotation {
        90 => (y, x),
        180 => (width - x, y),
        270 => (width - y, height - x),
        _ => (x, height - y),
    };
    let inv_unit = 1.0 / f64::from(transform.user_unit);
    (
        f64::from(transform.x0) + su * inv_unit,
        f64::from(transform.y0) + sv * inv_unit,
    )
}

#[allow(clippy::too_many_arguments)]
fn device_point_to_image_uv(
    dev_x: f64,
    dev_y: f64,
    scale: f32,
    offset_x: f32,
    offset_y: f32,
    page_transform: PageTransform,
    matrix: Matrix,
    det: f64,
) -> (f64, f64) {
    let inv_scale = 1.0 / f64::from(scale);
    let page_x = dev_x * inv_scale + f64::from(offset_x);
    let page_y = dev_y * inv_scale + f64::from(offset_y);
    let (pdf_x, pdf_y) = public_to_pdf_f64(page_transform, page_x, page_y);
    let dx = pdf_x - f64::from(matrix.e);
    let dy = pdf_y - f64::from(matrix.f);
    let u = (f64::from(matrix.d) * dx - f64::from(matrix.c) * dy) / det;
    let v = (-f64::from(matrix.b) * dx + f64::from(matrix.a) * dy) / det;
    (u, v)
}

fn quantize_box_edge_q16(value: f64, len: u32) -> u64 {
    let max_q = u64::from(len) << 16;
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    let scaled = value * IMAGE_Q16_SCALE as f64;
    if scaled >= max_q as f64 {
        return max_q;
    }
    ((scaled + 0.5).floor() as u64).min(max_q)
}

fn bilinear_q16_axis(pos: f64, len: u32) -> (u32, u32, u64) {
    if len <= 1 || !pos.is_finite() || pos <= 0.0 {
        return (0, 0, 0);
    }
    let last = len - 1;
    let last_f = f64::from(last);
    if pos >= last_f {
        return (last, last, 0);
    }
    let max_q = u64::from(last) << 16;
    let q = ((pos * IMAGE_Q16_SCALE as f64 + 0.5).floor() as u64).min(max_q);
    let i0 = (q >> 16) as u32;
    let w1 = q & 0xffff;
    if w1 == 0 {
        (i0, i0, 0)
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

fn bilinear_sample_q16_rgba(
    image: &docsight_core::DecodedImage,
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
    let wx0 = u128::from(IMAGE_Q16_SCALE - wx);
    let wx1 = u128::from(wx);
    let wy0 = u128::from(IMAGE_Q16_SCALE - wy);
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

fn area_box_sample_q16_rgba(
    image: &docsight_core::DecodedImage,
    fx0: u64,
    fx1: u64,
    fy0: u64,
    fy1: u64,
) -> [u8; 4] {
    let sx0 = (fx0 >> 16) as u32;
    let sx1 = ((fx1 + IMAGE_Q16_SCALE - 1) >> 16).min(u64::from(image.width)) as u32;
    let sy0 = (fy0 >> 16) as u32;
    let sy1 = ((fy1 + IMAGE_Q16_SCALE - 1) >> 16).min(u64::from(image.height)) as u32;
    let mut red_sum = 0_u128;
    let mut green_sum = 0_u128;
    let mut blue_sum = 0_u128;
    let mut alpha_sum = 0_u128;
    let mut total_weight = 0_u128;
    for sy in sy0..sy1 {
        let py0 = u64::from(sy) << 16;
        let py1 = py0 + IMAGE_Q16_SCALE;
        let wy = u128::from(fy1.min(py1).saturating_sub(fy0.max(py0)));
        if wy == 0 {
            continue;
        }
        for sx in sx0..sx1 {
            let px0 = u64::from(sx) << 16;
            let px1 = px0 + IMAGE_Q16_SCALE;
            let wx = u128::from(fx1.min(px1).saturating_sub(fx0.max(px0)));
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

fn bilinear_x_box_y_q16_rgba(
    image: &docsight_core::DecodedImage,
    x0: u32,
    x1: u32,
    wx: u64,
    fy0: u64,
    fy1: u64,
) -> [u8; 4] {
    let sy0 = (fy0 >> 16) as u32;
    let sy1 = ((fy1 + IMAGE_Q16_SCALE - 1) >> 16).min(u64::from(image.height)) as u32;
    let wx0 = u128::from(IMAGE_Q16_SCALE - wx);
    let wx1 = u128::from(wx);
    let mut red_sum = 0_u128;
    let mut green_sum = 0_u128;
    let mut blue_sum = 0_u128;
    let mut alpha_sum = 0_u128;
    let mut total_weight = 0_u128;
    for sy in sy0..sy1 {
        let py0 = u64::from(sy) << 16;
        let py1 = py0 + IMAGE_Q16_SCALE;
        let wy = u128::from(fy1.min(py1).saturating_sub(fy0.max(py0)));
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

fn box_x_bilinear_y_q16_rgba(
    image: &docsight_core::DecodedImage,
    fx0: u64,
    fx1: u64,
    y0: u32,
    y1: u32,
    wy: u64,
) -> [u8; 4] {
    let sx0 = (fx0 >> 16) as u32;
    let sx1 = ((fx1 + IMAGE_Q16_SCALE - 1) >> 16).min(u64::from(image.width)) as u32;
    let wy0 = u128::from(IMAGE_Q16_SCALE - wy);
    let wy1 = u128::from(wy);
    let mut red_sum = 0_u128;
    let mut green_sum = 0_u128;
    let mut blue_sum = 0_u128;
    let mut alpha_sum = 0_u128;
    let mut total_weight = 0_u128;
    for sx in sx0..sx1 {
        let px0 = u64::from(sx) << 16;
        let px1 = px0 + IMAGE_Q16_SCALE;
        let wx = u128::from(fx1.min(px1).saturating_sub(fx0.max(px0)));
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

fn rasterize_glyph_bitmap(
    glyph: &GlyphOutline,
    origin_x: f32,
    baseline_y: f32,
    scale_x: f32,
    scale_y: f32,
    max_bitmap_bytes: usize,
    scratch: &mut FillScratch,
) -> Option<GlyphBitmap> {
    let mut contours = std::mem::take(&mut scratch.contours);
    let mut pool = std::mem::take(&mut scratch.contour_pool);
    fill_glyph_contours(
        glyph,
        origin_x,
        baseline_y,
        scale_x,
        scale_y,
        &mut contours,
        &mut pool,
    );
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for point in contours.iter().flatten() {
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
    }
    if !min_x.is_finite()
        || !min_y.is_finite()
        || !max_x.is_finite()
        || !max_y.is_finite()
        || min_x > max_x
        || min_y > max_y
    {
        scratch.contours = contours;
        scratch.contour_pool = pool;
        return Some(GlyphBitmap {
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            alpha: Vec::new(),
        });
    }
    let min_x64 = f64::from(min_x).floor();
    let min_y64 = f64::from(min_y).floor();
    let max_x64 = f64::from(max_x).ceil();
    let max_y64 = f64::from(max_y).ceil();
    let i32_min = f64::from(i32::MIN);
    let i32_max = f64::from(i32::MAX);
    if min_x64 < i32_min || max_x64 > i32_max || min_y64 < i32_min || max_y64 > i32_max {
        scratch.contours = contours;
        scratch.contour_pool = pool;
        return None;
    }
    let px0_i64 = min_x64 as i64;
    let py0_i64 = min_y64 as i64;
    let px1_i64 = max_x64 as i64;
    let py1_i64 = max_y64 as i64;
    let span_w = px1_i64.checked_sub(px0_i64)?;
    let span_h = py1_i64.checked_sub(py0_i64)?;
    if span_w <= 0 || span_h <= 0 {
        scratch.contours = contours;
        scratch.contour_pool = pool;
        return Some(GlyphBitmap {
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            alpha: Vec::new(),
        });
    }
    let (Ok(width), Ok(height), Ok(left), Ok(top)) = (
        usize::try_from(span_w),
        usize::try_from(span_h),
        i32::try_from(px0_i64),
        i32::try_from(py0_i64),
    ) else {
        scratch.contours = contours;
        scratch.contour_pool = pool;
        return None;
    };
    let Some(pixel_len) = width.checked_mul(height) else {
        scratch.contours = contours;
        scratch.contour_pool = pool;
        return None;
    };
    if pixel_len > max_bitmap_bytes {
        scratch.contours = contours;
        scratch.contour_pool = pool;
        return None;
    }
    let mut alpha = Vec::new();
    if alpha.try_reserve_exact(pixel_len).is_err() {
        scratch.contours = contours;
        scratch.contour_pool = pool;
        return None;
    }
    alpha.resize(pixel_len, 0);
    let px0 = left;
    let py0 = top;
    let px1 = px1_i64 as i32;
    let py1 = py1_i64 as i32;
    scratch.edges.clear();
    for (ordinal, edge) in contours
        .iter()
        .flat_map(|contour| contour.windows(2))
        .enumerate()
    {
        scratch.edges.push(ScanEdge {
            start: edge[0],
            end: edge[1],
            min_y: edge[0].y.min(edge[1].y),
            max_y: edge[0].y.max(edge[1].y),
            ordinal,
        });
    }
    scratch.edges.sort_by(|left, right| {
        left.min_y
            .total_cmp(&right.min_y)
            .then_with(|| left.ordinal.cmp(&right.ordinal))
    });
    scratch.active_edges.clear();
    scratch.next_edge = 0;
    for y in py0..py1 {
        let row_base = (y - py0) as usize * width;
        for sample_y in [0.125, 0.375, 0.625, 0.875] {
            let scan_y = y as f32 + sample_y;
            while scratch.next_edge < scratch.edges.len()
                && (scratch.edges[scratch.next_edge].min_y.is_nan()
                    || scratch.edges[scratch.next_edge].min_y <= scan_y)
            {
                if !scratch.edges[scratch.next_edge].min_y.is_nan() {
                    scratch.active_edges.push(scratch.next_edge);
                }
                scratch.next_edge += 1;
            }
            scratch
                .active_edges
                .retain(|index| scratch.edges[*index].max_y > scan_y);
            scanline_spans_into(
                &scratch.edges,
                &scratch.active_edges,
                scan_y,
                false,
                &mut scratch.crossings,
                &mut scratch.spans,
            );
            if scratch.spans.is_empty() {
                continue;
            }
            accumulate_spans_row(
                &scratch.spans,
                None,
                px0,
                px1,
                1.0,
                0.0,
                &mut alpha[row_base..row_base + width],
            );
        }
    }
    scratch.contours = contours;
    scratch.contour_pool = pool;
    Some(GlyphBitmap {
        left,
        top,
        width,
        height,
        alpha,
    })
}

#[allow(clippy::too_many_arguments)]
fn blit_glyph_bitmap(
    pixels: &mut [u8],
    canvas_width: u32,
    band_y0: i32,
    band_h: u32,
    dest_x: i32,
    dest_y: i32,
    bitmap: &GlyphBitmap,
    color: Color,
    paint_alpha_256: u16,
    alpha_row: &mut Vec<u16>,
) {
    if bitmap.width == 0 || bitmap.height == 0 || paint_alpha_256 == 0 {
        return;
    }
    let (Ok(bw_i32), Ok(bh_i32)) = (i32::try_from(bitmap.width), i32::try_from(bitmap.height))
    else {
        return;
    };
    let width_i64 = i64::from(canvas_width);
    let band_y0_i64 = i64::from(band_y0);
    let band_y1_i64 = band_y0_i64.saturating_add(i64::from(band_h));
    let dest_x64 = i64::from(dest_x);
    let dest_y64 = i64::from(dest_y);
    let x0 = dest_x64.max(0);
    let y0 = dest_y64.max(band_y0_i64);
    let x1 = dest_x64.saturating_add(i64::from(bw_i32)).min(width_i64);
    let y1 = dest_y64.saturating_add(i64::from(bh_i32)).min(band_y1_i64);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let (Ok(skip_x), Ok(copy_w)) = (usize::try_from(x0 - dest_x64), usize::try_from(x1 - x0))
    else {
        return;
    };
    let canvas_w = canvas_width as usize;
    alpha_row.resize(copy_w.min(TILE_SIZE as usize), 0);
    for y in y0..y1 {
        let Ok(src_y) = usize::try_from(y - dest_y64) else {
            continue;
        };
        let src_start = src_y * bitmap.width + skip_x;
        let dst_start = ((y - band_y0_i64) as usize * canvas_w + x0 as usize) * 3;
        let mut offset = 0_usize;
        while offset < copy_w {
            let chunk = (copy_w - offset).min(TILE_SIZE as usize);
            let mut any_nonzero = false;
            for (dst, &count) in alpha_row[..chunk]
                .iter_mut()
                .zip(&bitmap.alpha[src_start + offset..src_start + offset + chunk])
            {
                if count == 0 {
                    *dst = 0;
                } else {
                    *dst = (u16::from(count) * paint_alpha_256 + 8) >> 4;
                    any_nonzero = true;
                }
            }
            if any_nonzero {
                let row_dst = dst_start + offset * 3;
                blend_row_u8(
                    &mut pixels[row_dst..row_dst + chunk * 3],
                    color,
                    &alpha_row[..chunk],
                );
            }
            offset += chunk;
        }
    }
}

#[derive(Clone, Copy)]
enum ResolvedClips {
    None,
    Empty,
    AxisRect([f32; 4]),
    General { bounds: Option<[f32; 4]> },
}

impl ResolvedClips {
    fn bounds(self) -> Option<[f32; 4]> {
        match self {
            Self::AxisRect(rect) => Some(rect),
            Self::General { bounds } => bounds,
            Self::None | Self::Empty => None,
        }
    }
}

fn resolve_clips(clips: &[ClipId], clip_arena: &ClipArena) -> ResolvedClips {
    if clips.is_empty() {
        return ResolvedClips::None;
    }
    let mut all_axis_rect = true;
    let mut intersected: Option<[f32; 4]> = None;
    for &id in clips {
        let Some(clip) = clip_arena.get(id) else {
            return ResolvedClips::Empty;
        };
        if clip.polygons.is_empty() {
            return ResolvedClips::Empty;
        }
        if let Some([x0, y0, x1, y1]) = clip.bounds {
            intersected = Some(match intersected {
                Some([ix0, iy0, ix1, iy1]) => [ix0.max(x0), iy0.max(y0), ix1.min(x1), iy1.min(y1)],
                None => [x0, y0, x1, y1],
            });
        }
        all_axis_rect &= clip.axis_rect.is_some();
    }
    if let Some([x0, y0, x1, y1]) = intersected
        && (x0 >= x1 || y0 >= y1)
    {
        return ResolvedClips::Empty;
    }
    if all_axis_rect && let Some(rect) = intersected {
        return ResolvedClips::AxisRect(rect);
    }
    ResolvedClips::General {
        bounds: intersected,
    }
}

fn accumulate_spans_row(
    spans: &[(f32, f32)],
    clip_x: Option<(f32, f32)>,
    x0: i32,
    x1: i32,
    scale: f32,
    offset_x: f32,
    coverage: &mut [u8],
) {
    let x0_f = f64::from(x0);
    let x1_f = f64::from(x1);
    let scale_f = f64::from(scale);
    let offset_f = f64::from(offset_x);
    for &(raw_s0, raw_s1) in spans {
        if raw_s0.is_nan() || raw_s1.is_nan() {
            continue;
        }
        let (s0, s1) = match clip_x {
            Some((cx0, cx1)) => (raw_s0.max(cx0), raw_s1.min(cx1)),
            None => (raw_s0, raw_s1),
        };
        if s0.is_nan() || s1.is_nan() || s0 >= s1 {
            continue;
        }
        let mut px_start =
            (((f64::from(s0) - offset_f) * scale_f).floor() - 1.0).clamp(x0_f, x1_f) as i32;
        let mut px_end =
            (((f64::from(s1) - offset_f) * scale_f).ceil() + 1.0).clamp(x0_f, x1_f) as i32;
        while px_start > x0 && ((px_start - 1) as f32 + 0.875) / scale + offset_x >= s0 {
            px_start -= 1;
        }
        while px_end < x1 && (px_end as f32 + 0.125) / scale + offset_x < s1 {
            px_end += 1;
        }
        if px_start >= px_end {
            continue;
        }
        let mut full_start = px_start;
        while full_start < px_end && (full_start as f32 + 0.125) / scale + offset_x < s0 {
            let mut hits = 0_u8;
            for sample_x in [0.125_f32, 0.375, 0.625, 0.875] {
                let px = (full_start as f32 + sample_x) / scale + offset_x;
                if px >= s0 && px < s1 {
                    hits += 1;
                }
            }
            if hits != 0 {
                let idx = (full_start - x0) as usize;
                coverage[idx] = coverage[idx].saturating_add(hits);
            }
            full_start += 1;
        }
        let mut full_end = px_end;
        while full_end > full_start && ((full_end - 1) as f32 + 0.875) / scale + offset_x >= s1 {
            full_end -= 1;
            let mut hits = 0_u8;
            for sample_x in [0.125_f32, 0.375, 0.625, 0.875] {
                let px = (full_end as f32 + sample_x) / scale + offset_x;
                if px >= s0 && px < s1 {
                    hits += 1;
                }
            }
            if hits != 0 {
                let idx = (full_end - x0) as usize;
                coverage[idx] = coverage[idx].saturating_add(hits);
            }
        }
        if full_start < full_end {
            let start_idx = (full_start - x0) as usize;
            let end_idx = (full_end - x0) as usize;
            for slot in &mut coverage[start_idx..end_idx] {
                *slot = slot.saturating_add(4);
            }
        }
    }
}

fn axis_row_clip_mask(y: i32, cy0: f32, cy1: f32, scale: f32, offset_y: f32) -> u16 {
    let mut row_mask = 0_u16;
    for (row, sample_y) in [0.125_f32, 0.375, 0.625, 0.875].iter().enumerate() {
        let py = (y as f32 + *sample_y) / scale + offset_y;
        if py >= cy0 && py < cy1 {
            row_mask |= 0x000f_u16 << (row * 4);
        }
    }
    row_mask
}

fn axis_col_clip_mask(x: i32, cx0: f32, cx1: f32, scale: f32, offset_x: f32) -> u16 {
    let left = (x as f32 + 0.125) / scale + offset_x;
    let right = (x as f32 + 0.875) / scale + offset_x;
    if left >= cx0 && right < cx1 {
        return u16::MAX;
    }
    if right < cx0 || left >= cx1 {
        return 0;
    }
    let mut col_mask = 0_u16;
    for (col, sample_x) in [0.125_f32, 0.375, 0.625, 0.875].iter().enumerate() {
        let px = (x as f32 + *sample_x) / scale + offset_x;
        if px >= cx0 && px < cx1 {
            col_mask |= 0x1111_u16 << col;
        }
    }
    col_mask
}

fn pixel_bound_floor(value: f32, offset: f32, scale: f32) -> i32 {
    if value.is_finite() {
        ((value - offset) * scale).floor() as i32
    } else {
        0
    }
}

fn pixel_bound_ceil(value: f32, offset: f32, scale: f32) -> i32 {
    if value.is_finite() {
        ((value - offset) * scale).ceil() as i32
    } else {
        0
    }
}

#[allow(clippy::too_many_arguments)]
fn mark_segment_strip_samples(
    masks: &mut [u16],
    area: &PixelArea,
    start: Point,
    end: Point,
    half_width: f32,
    strip_reach: f32,
    scale: f32,
    offset_x: f32,
    offset_y: f32,
) {
    let direction = subtract(end, start);
    let squared_length = dot(direction, direction);
    if squared_length <= f32::EPSILON {
        return;
    }
    let length = squared_length.sqrt();
    let bounds = PointBounds::around(&[start, end], strip_reach);
    let x0 = pixel_bound_floor(bounds.min_x, offset_x, scale).max(area.x0);
    let y0 = pixel_bound_floor(bounds.min_y, offset_y, scale).max(area.y0);
    let x1 = pixel_bound_ceil(bounds.max_x, offset_x, scale).min(area.x1);
    let y1 = pixel_bound_ceil(bounds.max_y, offset_y, scale).min(area.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let inv_dir_y = if direction.y.abs() > 1e-4 {
        let dir_x = f64::from(direction.x);
        let dir_y = f64::from(direction.y);
        let slope_x = dir_x / dir_y;
        let x_pad =
            (f64::from(half_width) * f64::from(length)) / dir_y.abs() + 1.0 / f64::from(scale);
        (slope_x.is_finite() && x_pad.is_finite()).then_some((slope_x, x_pad))
    } else {
        None
    };
    let start_x_f = f64::from(start.x);
    let start_y_f = f64::from(start.y);
    let scale_f = f64::from(scale);
    let offset_y_f = f64::from(offset_y);
    let area_width = (area.x1 - area.x0) as usize;
    for y in y0..y1 {
        let (row_x0, row_x1) = if let Some((slope_x, x_pad)) = inv_dir_y {
            let py_lo = (f64::from(y) + 0.125) / scale_f + offset_y_f;
            let py_hi = (f64::from(y) + 0.875) / scale_f + offset_y_f;
            let cx_lo = start_x_f + slope_x * (py_lo - start_y_f);
            let cx_hi = start_x_f + slope_x * (py_hi - start_y_f);
            let min_x = (cx_lo.min(cx_hi) - x_pad) as f32;
            let max_x = (cx_lo.max(cx_hi) + x_pad) as f32;
            (
                pixel_bound_floor(min_x, offset_x, scale).max(x0),
                pixel_bound_ceil(max_x, offset_x, scale).min(x1),
            )
        } else {
            (x0, x1)
        };
        if row_x0 >= row_x1 {
            continue;
        }
        let sample_ys = [
            (y as f32 + 0.125) / scale + offset_y,
            (y as f32 + 0.375) / scale + offset_y,
            (y as f32 + 0.625) / scale + offset_y,
            (y as f32 + 0.875) / scale + offset_y,
        ];
        let row_base = (y - area.y0) as usize * area_width;
        for x in row_x0..row_x1 {
            let index = row_base + (x - area.x0) as usize;
            let mut mask = masks[index];
            if mask == u16::MAX {
                continue;
            }
            let sample_xs = [
                (x as f32 + 0.125) / scale + offset_x,
                (x as f32 + 0.375) / scale + offset_x,
                (x as f32 + 0.625) / scale + offset_x,
                (x as f32 + 0.875) / scale + offset_x,
            ];
            for (row_idx, &py) in sample_ys.iter().enumerate() {
                let ry = py - start.y;
                for (col_idx, &px) in sample_xs.iter().enumerate() {
                    let bit = row_idx * 4 + col_idx;
                    if mask & (1 << bit) != 0 {
                        continue;
                    }
                    let rx = px - start.x;
                    let projection = (rx * direction.x + ry * direction.y) / squared_length;
                    if (0.0..=1.0).contains(&projection)
                        && (direction.x * ry - direction.y * rx).abs() / length <= half_width
                    {
                        mask |= 1 << bit;
                    }
                }
            }
            masks[index] = mask;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn mark_prepared_join(
    masks: &mut [u16],
    area: &PixelArea,
    previous: Point,
    current: Point,
    next: Point,
    half_width: f32,
    style: &StrokeStyle,
    margin: f32,
    scale: f32,
    offset_x: f32,
    offset_y: f32,
) {
    let incoming = normalize(subtract(current, previous));
    let outgoing = normalize(subtract(next, current));
    let turn = cross(incoming, outgoing);
    if turn.abs() <= 0.000_001 {
        return;
    }
    if style.join == LineJoin::Round {
        let bounds = PointBounds::around(&[current], half_width + margin);
        mark_samples_at(masks, area, bounds, scale, offset_x, offset_y, |point| {
            distance(point, current) <= half_width
        });
        return;
    }
    let side = -turn.signum();
    let outer_incoming = add(
        current,
        scale_point(left_normal(incoming), side * half_width),
    );
    let outer_outgoing = add(
        current,
        scale_point(left_normal(outgoing), side * half_width),
    );
    let mut polygon = [current; 5];
    polygon[1] = outer_incoming;
    let mut len = 2_usize;
    if style.join == LineJoin::Miter {
        let denominator = cross(incoming, outgoing);
        let parameter = cross(subtract(outer_outgoing, outer_incoming), outgoing) / denominator;
        let miter = add(outer_incoming, scale_point(incoming, parameter));
        if distance(current, miter) <= half_width * style.miter_limit {
            polygon[len] = miter;
            len += 1;
        }
    }
    polygon[len] = outer_outgoing;
    polygon[len + 1] = current;
    len += 2;
    let bounds = PointBounds::around(&polygon[..len], margin);
    mark_samples_at(masks, area, bounds, scale, offset_x, offset_y, |point| {
        winding_number(point, &polygon[..len]) != 0
    });
}

fn mark_samples_at(
    masks: &mut [u16],
    area: &PixelArea,
    bounds: PointBounds,
    scale: f32,
    offset_x: f32,
    offset_y: f32,
    contains: impl Fn(Point) -> bool,
) {
    let x0 = if bounds.min_x.is_finite() {
        ((bounds.min_x - offset_x) * scale).floor() as i32
    } else {
        0
    }
    .max(area.x0);
    let y0 = if bounds.min_y.is_finite() {
        ((bounds.min_y - offset_y) * scale).floor() as i32
    } else {
        0
    }
    .max(area.y0);
    let x1 = if bounds.max_x.is_finite() {
        ((bounds.max_x - offset_x) * scale).ceil() as i32
    } else {
        0
    }
    .min(area.x1);
    let y1 = if bounds.max_y.is_finite() {
        ((bounds.max_y - offset_y) * scale).ceil() as i32
    } else {
        0
    }
    .min(area.y1);
    for y in y0..y1 {
        for x in x0..x1 {
            let index = area.index(x, y);
            let mut mask = masks[index];
            if mask == u16::MAX {
                continue;
            }
            for (bit, (sample_x, sample_y)) in COVERAGE_SAMPLES.iter().enumerate() {
                if mask & (1 << bit) == 0
                    && contains(sample_point_values(
                        x, y, *sample_x, *sample_y, scale, offset_x, offset_y,
                    ))
                {
                    mask |= 1 << bit;
                }
            }
            masks[index] = mask;
        }
    }
}

fn recycle_point_vecs(vecs: &mut Vec<Vec<Point>>, pool: &mut Vec<Vec<Point>>) {
    for mut vec in vecs.drain(..) {
        vec.clear();
        pool.push(vec);
    }
}

fn sample_point_values(
    x: i32,
    y: i32,
    sample_x: f32,
    sample_y: f32,
    scale: f32,
    offset_x: f32,
    offset_y: f32,
) -> Point {
    Point {
        x: (x as f32 + sample_x) / scale + offset_x,
        y: (y as f32 + sample_y) / scale + offset_y,
    }
}

fn all_clips_contain(clips: &[ClipId], clip_arena: &ClipArena, point: Point) -> bool {
    clips.iter().all(|&id| {
        clip_arena
            .get(id)
            .is_some_and(|clip| clip_contains(clip, point))
    })
}

fn clip_contains(clip: &ClipRegion, point: Point) -> bool {
    if let Some([min_x, min_y, max_x, max_y]) = clip.axis_rect {
        return point.x >= min_x && point.x < max_x && point.y >= min_y && point.y < max_y;
    }
    if let Some([min_x, min_y, max_x, max_y]) = clip.bounds
        && (point.x < min_x || point.x > max_x || point.y < min_y || point.y > max_y)
    {
        return false;
    }
    if clip.even_odd {
        clip.polygons
            .iter()
            .filter(|polygon| winding_number(point, polygon) != 0)
            .count()
            % 2
            == 1
    } else {
        clip.polygons
            .iter()
            .map(|polygon| winding_number(point, polygon))
            .sum::<i32>()
            != 0
    }
}

fn scanline_spans_into(
    edges: &[ScanEdge],
    active_edges: &[usize],
    y: f32,
    even_odd: bool,
    crossings: &mut Vec<(f32, i32, usize)>,
    spans: &mut Vec<(f32, f32)>,
) {
    crossings.clear();
    for &edge_index in active_edges {
        let edge = &edges[edge_index];
        let start = edge.start;
        let end = edge.end;
        let delta = if start.y <= y && end.y > y {
            1
        } else if start.y > y && end.y <= y {
            -1
        } else {
            continue;
        };
        let amount = (y - start.y) / (end.y - start.y);
        crossings.push((start.x + amount * (end.x - start.x), delta, edge.ordinal));
    }
    crossings.sort_by(|first, second| {
        first
            .0
            .total_cmp(&second.0)
            .then_with(|| first.2.cmp(&second.2))
    });
    spans.clear();
    let mut winding = 0i32;
    let mut parity = false;
    let mut previous = None;
    let mut cursor = 0usize;
    while cursor < crossings.len() {
        let x = crossings[cursor].0;
        let inside = if even_odd { parity } else { winding != 0 };
        if let Some(start) = previous
            && inside
            && start < x
        {
            spans.push((start, x));
        }
        let mut delta = 0i32;
        let mut count = 0usize;
        while cursor < crossings.len() && crossings[cursor].0 == x {
            delta += crossings[cursor].1;
            count += 1;
            cursor += 1;
        }
        winding -= delta;
        if !count.is_multiple_of(2) {
            parity = !parity;
        }
        previous = Some(x);
    }
}

#[derive(Clone, Debug)]
struct StrokePiece {
    points: Vec<Point>,
    closed: bool,
}

struct StrokePieceRef<'a> {
    points: &'a [Point],
    closed: bool,
}

struct PixelArea {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl PixelArea {
    fn len(&self) -> usize {
        (self.x1 - self.x0) as usize * (self.y1 - self.y0) as usize
    }

    fn index(&self, x: i32, y: i32) -> usize {
        (y - self.y0) as usize * (self.x1 - self.x0) as usize + (x - self.x0) as usize
    }
}

struct PointBounds {
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
}

impl PointBounds {
    fn around(points: &[Point], reach: f32) -> Self {
        let mut bounds = Self {
            min_x: f32::INFINITY,
            min_y: f32::INFINITY,
            max_x: f32::NEG_INFINITY,
            max_y: f32::NEG_INFINITY,
        };
        for point in points {
            bounds.min_x = bounds.min_x.min(point.x - reach);
            bounds.min_y = bounds.min_y.min(point.y - reach);
            bounds.max_x = bounds.max_x.max(point.x + reach);
            bounds.max_y = bounds.max_y.max(point.y + reach);
        }
        bounds
    }
}

fn dashed_pieces_into(
    points: &[Point],
    pattern: &[f32],
    phase: f32,
    effective: &mut Vec<f32>,
    pool: &mut Vec<Vec<Point>>,
    result: &mut Vec<StrokePiece>,
) {
    if points.len() < 2 {
        return;
    }
    effective.clear();
    effective.extend_from_slice(pattern);
    if effective.len() % 2 == 1 {
        effective.extend_from_slice(pattern);
    }
    let total = effective.iter().sum::<f32>();
    let mut offset = phase % total;
    let mut pattern_index = 0usize;
    for _ in 0..effective.len() {
        let length = effective[pattern_index];
        if length > 0.0 && offset < length {
            break;
        }
        if length > 0.0 {
            offset -= length;
        }
        pattern_index = (pattern_index + 1) % effective.len();
    }
    let mut remaining = effective[pattern_index] - offset;
    let mut on = pattern_index.is_multiple_of(2);
    let mut current = pool.pop().unwrap_or_default();
    for pair in points.windows(2) {
        let start = pair[0];
        let end = pair[1];
        let length = distance(start, end);
        if length <= f32::EPSILON {
            continue;
        }
        let mut traversed = 0.0;
        while traversed < length {
            while remaining <= f32::EPSILON {
                if !on && current.len() >= 2 {
                    let completed = std::mem::replace(&mut current, pool.pop().unwrap_or_default());
                    result.push(StrokePiece {
                        points: completed,
                        closed: false,
                    });
                }
                pattern_index = (pattern_index + 1) % effective.len();
                on = pattern_index.is_multiple_of(2);
                remaining = effective[pattern_index];
            }
            let consumed = remaining.min(length - traversed);
            let segment_start = interpolate(start, end, traversed / length);
            let segment_end = interpolate(start, end, (traversed + consumed) / length);
            if on {
                if current.last().copied() != Some(segment_start) {
                    current.push(segment_start);
                }
                current.push(segment_end);
            } else if current.len() >= 2 {
                let completed = std::mem::replace(&mut current, pool.pop().unwrap_or_default());
                result.push(StrokePiece {
                    points: completed,
                    closed: false,
                });
            }
            traversed += consumed;
            remaining -= consumed;
        }
    }
    if current.len() >= 2 {
        result.push(StrokePiece {
            points: current,
            closed: false,
        });
    } else {
        current.clear();
        pool.push(current);
    }
}

#[cfg(test)]
fn dashed_pieces(points: &[Point], pattern: &[f32], phase: f32) -> Vec<StrokePiece> {
    if points.len() < 2 {
        return Vec::new();
    }
    let closed = points.first() == points.last();
    if pattern.is_empty() {
        return vec![StrokePiece {
            points: points.to_vec(),
            closed,
        }];
    }
    let mut effective = Vec::new();
    let mut pool = Vec::new();
    let mut result = Vec::new();
    dashed_pieces_into(
        points,
        pattern,
        phase,
        &mut effective,
        &mut pool,
        &mut result,
    );
    result
}

#[cfg(test)]
fn stroke_contains(
    piece: &StrokePiece,
    point: Point,
    half_width: f32,
    style: &StrokeStyle,
) -> bool {
    if piece
        .points
        .windows(2)
        .any(|pair| point_in_segment_strip(point, pair[0], pair[1], half_width))
    {
        return true;
    }
    let vertices = if piece.closed && piece.points.len() > 2 {
        &piece.points[..piece.points.len() - 1]
    } else {
        &piece.points[..]
    };
    if piece.closed {
        for index in 0..vertices.len() {
            let previous = vertices[(index + vertices.len() - 1) % vertices.len()];
            let current = vertices[index];
            let next = vertices[(index + 1) % vertices.len()];
            if point_in_join(point, previous, current, next, half_width, style) {
                return true;
            }
        }
    } else {
        for window in vertices.windows(3) {
            if point_in_join(point, window[0], window[1], window[2], half_width, style) {
                return true;
            }
        }
        if vertices.len() >= 2
            && (point_in_cap(point, vertices[0], vertices[1], half_width, style.cap)
                || point_in_cap(
                    point,
                    vertices[vertices.len() - 1],
                    vertices[vertices.len() - 2],
                    half_width,
                    style.cap,
                ))
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
fn point_in_segment_strip(point: Point, start: Point, end: Point, half_width: f32) -> bool {
    let direction = subtract(end, start);
    let squared_length = dot(direction, direction);
    if squared_length <= f32::EPSILON {
        return false;
    }
    let relative = subtract(point, start);
    let projection = dot(relative, direction) / squared_length;
    if !(0.0..=1.0).contains(&projection) {
        return false;
    }
    cross(direction, relative).abs() / squared_length.sqrt() <= half_width
}

#[cfg(test)]
fn point_in_cap(
    point: Point,
    endpoint: Point,
    adjacent: Point,
    half_width: f32,
    cap: LineCap,
) -> bool {
    match cap {
        LineCap::Butt => false,
        LineCap::Round => distance(point, endpoint) <= half_width,
        LineCap::Square => {
            let direction = normalize(subtract(endpoint, adjacent));
            let relative = subtract(point, endpoint);
            let along = dot(relative, direction);
            let perpendicular = cross(direction, relative).abs();
            (0.0..=half_width).contains(&along) && perpendicular <= half_width
        }
    }
}

#[cfg(test)]
fn point_in_join(
    point: Point,
    previous: Point,
    current: Point,
    next: Point,
    half_width: f32,
    style: &StrokeStyle,
) -> bool {
    let incoming = normalize(subtract(current, previous));
    let outgoing = normalize(subtract(next, current));
    let turn = cross(incoming, outgoing);
    if turn.abs() <= 0.000_001 {
        return false;
    }
    if style.join == LineJoin::Round {
        return distance(point, current) <= half_width;
    }
    let side = -turn.signum();
    let outer_incoming = add(
        current,
        scale_point(left_normal(incoming), side * half_width),
    );
    let outer_outgoing = add(
        current,
        scale_point(left_normal(outgoing), side * half_width),
    );
    let mut polygon = [current; 5];
    polygon[1] = outer_incoming;
    let mut len = 2_usize;
    if style.join == LineJoin::Miter {
        let denominator = cross(incoming, outgoing);
        let parameter = cross(subtract(outer_outgoing, outer_incoming), outgoing) / denominator;
        let miter = add(outer_incoming, scale_point(incoming, parameter));
        if distance(current, miter) <= half_width * style.miter_limit {
            polygon[len] = miter;
            len += 1;
        }
    }
    polygon[len] = outer_outgoing;
    polygon[len + 1] = current;
    len += 2;
    winding_number(point, &polygon[..len]) != 0
}

fn normalize(point: Point) -> Point {
    let length = (point.x * point.x + point.y * point.y).sqrt();
    if length <= f32::EPSILON {
        Point { x: 0.0, y: 0.0 }
    } else {
        Point {
            x: point.x / length,
            y: point.y / length,
        }
    }
}

fn left_normal(point: Point) -> Point {
    Point {
        x: -point.y,
        y: point.x,
    }
}

fn add(first: Point, second: Point) -> Point {
    Point {
        x: first.x + second.x,
        y: first.y + second.y,
    }
}

fn subtract(first: Point, second: Point) -> Point {
    Point {
        x: first.x - second.x,
        y: first.y - second.y,
    }
}

fn scale_point(point: Point, factor: f32) -> Point {
    Point {
        x: point.x * factor,
        y: point.y * factor,
    }
}

fn dot(first: Point, second: Point) -> f32 {
    first.x * second.x + first.y * second.y
}

fn cross(first: Point, second: Point) -> f32 {
    first.x * second.y - first.y * second.x
}

fn distance(first: Point, second: Point) -> f32 {
    let difference = subtract(first, second);
    dot(difference, difference).sqrt()
}

fn interpolate(start: Point, end: Point, amount: f32) -> Point {
    Point {
        x: start.x + (end.x - start.x) * amount,
        y: start.y + (end.y - start.y) * amount,
    }
}

fn flatten_subpaths_into(
    path: &[PathSegment],
    tolerance: f32,
    result: &mut Vec<Vec<Point>>,
    pool: &mut Vec<Vec<Point>>,
) -> Result<(), DocsightError> {
    let mut current = pool.pop().unwrap_or_default();
    let mut cursor = None;
    for segment in path {
        match segment {
            PathSegment::Move(point) => {
                if !current.is_empty() {
                    let completed = std::mem::replace(&mut current, pool.pop().unwrap_or_default());
                    result.push(completed);
                }
                current.push(*point);
                cursor = Some(*point);
            }
            PathSegment::Line(point) => {
                if cursor.is_none() {
                    current.clear();
                    pool.push(current);
                    return Err(malformed_path("line segment has no starting point"));
                }
                current.push(*point);
                cursor = Some(*point);
            }
            PathSegment::Cubic(control1, control2, end) => {
                let Some(start) = cursor else {
                    current.clear();
                    pool.push(current);
                    return Err(malformed_path("curve has no starting point"));
                };
                if let Err(error) = flatten_cubic(
                    start,
                    *control1,
                    *control2,
                    *end,
                    tolerance,
                    0,
                    &mut current,
                ) {
                    current.clear();
                    pool.push(current);
                    return Err(error);
                }
                cursor = Some(*end);
            }
            PathSegment::Close => {
                if let Some(first) = current.first().copied()
                    && current.last().copied() != Some(first)
                {
                    current.push(first);
                }
            }
        }
    }
    if !current.is_empty() {
        result.push(current);
    } else {
        pool.push(current);
    }
    Ok(())
}

fn flatten_cubic(
    start: Point,
    first: Point,
    second: Point,
    end: Point,
    tolerance: f32,
    depth: u8,
    output: &mut Vec<Point>,
) -> Result<(), DocsightError> {
    if depth >= 16 || cubic_flatness(start, first, second, end) <= tolerance {
        output
            .try_reserve(1)
            .map_err(|_| DocsightError::ResourceLimit {
                resource: "rasterized PDF curve points".to_owned(),
                limit: output.len().saturating_add(1) as u64,
            })?;
        output.push(end);
        return Ok(());
    }
    let start_first = midpoint(start, first);
    let first_second = midpoint(first, second);
    let second_end = midpoint(second, end);
    let left_second = midpoint(start_first, first_second);
    let right_first = midpoint(first_second, second_end);
    let middle = midpoint(left_second, right_first);
    flatten_cubic(
        start,
        start_first,
        left_second,
        middle,
        tolerance,
        depth + 1,
        output,
    )?;
    flatten_cubic(
        middle,
        right_first,
        second_end,
        end,
        tolerance,
        depth + 1,
        output,
    )
}

fn cubic_flatness(start: Point, first: Point, second: Point, end: Point) -> f32 {
    point_line_distance(first, start, end).max(point_line_distance(second, start, end))
}

fn point_line_distance(point: Point, start: Point, end: Point) -> f32 {
    let direction = subtract(end, start);
    let length = dot(direction, direction).sqrt();
    if length <= f32::EPSILON {
        distance(point, start)
    } else {
        cross(direction, subtract(point, start)).abs() / length
    }
}

fn midpoint(first: Point, second: Point) -> Point {
    Point {
        x: (first.x + second.x) / 2.0,
        y: (first.y + second.y) / 2.0,
    }
}

fn winding_number(point: Point, polygon: &[Point]) -> i32 {
    polygon.windows(2).fold(0, |winding, edge| {
        let first = edge[0];
        let second = edge[1];
        if first.y <= point.y && second.y > point.y && is_left(first, second, point) > 0.0 {
            winding + 1
        } else if first.y > point.y && second.y <= point.y && is_left(first, second, point) < 0.0 {
            winding - 1
        } else {
            winding
        }
    })
}

fn is_left(first: Point, second: Point, point: Point) -> f32 {
    (second.x - first.x) * (point.y - first.y) - (point.x - first.x) * (second.y - first.y)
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

fn malformed_path(message: &str) -> DocsightError {
    DocsightError::MalformedDocument {
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::font::FontPoint;

    fn make_test_canvas(
        width: u32,
        height: u32,
        scale: f32,
        offset_x: f32,
        offset_y: f32,
    ) -> Canvas {
        Canvas {
            width,
            band_y0: 0,
            band_h: height,
            channels: 3,
            pixels: vec![255; (width * height * 3) as usize],
            scale,
            dpi: (scale * 72.0).round() as u16,
            offset_x,
            offset_y,
            fill_scratch: FillScratch::default(),
            stroke_scratch: StrokeScratch::default(),
            glyph_cache: GlyphBitmapCache::default(),
            culled_commands: 0,
        }
    }

    fn brute_force_masks(
        canvas: &Canvas,
        area: &PixelArea,
        pieces: &[StrokePiece],
        half_width: f32,
        style: &StrokeStyle,
    ) -> Vec<u16> {
        let mut masks = vec![0u16; area.len()];
        for y in area.y0..area.y1 {
            for x in area.x0..area.x1 {
                let mut mask = 0u16;
                for (bit, (sample_x, sample_y)) in COVERAGE_SAMPLES.iter().enumerate() {
                    let point = sample_point_values(
                        x,
                        y,
                        *sample_x,
                        *sample_y,
                        canvas.scale,
                        canvas.offset_x,
                        canvas.offset_y,
                    );
                    if pieces
                        .iter()
                        .any(|piece| stroke_contains(piece, point, half_width, style))
                    {
                        mask |= 1 << bit;
                    }
                }
                masks[area.index(x, y)] = mask;
            }
        }
        masks
    }

    #[test]
    fn culled_stroke_coverage_matches_testing_every_primitive_at_every_pixel() {
        let mut canvas = make_test_canvas(64, 64, 1.75, 3.3, -2.1);
        let point = |x: f32, y: f32| Point { x, y };
        let zigzag = vec![
            point(4.0, 5.0),
            point(30.0, 8.0),
            point(10.0, 20.0),
            point(40.0, 33.0),
            point(38.0, 34.5),
            point(39.0, 34.6),
            point(20.0, 38.0),
        ];
        let open = StrokePiece {
            points: zigzag.clone(),
            closed: false,
        };
        let closed = StrokePiece {
            points: vec![
                point(8.0, 22.0),
                point(30.0, 36.0),
                point(5.0, 38.0),
                point(8.0, 22.0),
            ],
            closed: true,
        };
        let piece_sets = [vec![open, closed], dashed_pieces(&zigzag, &[5.0, 3.0], 1.5)];
        let mut compared = 0;
        for width in [0.0, 1.0, 5.5] {
            for join in [LineJoin::Miter, LineJoin::Round, LineJoin::Bevel] {
                for cap in [LineCap::Butt, LineCap::Round, LineCap::Square] {
                    for miter_limit in [1.0, 1.5, 10.0] {
                        let style = StrokeStyle {
                            width,
                            cap,
                            join,
                            miter_limit,
                            dash: Vec::new(),
                            dash_phase: 0.0,
                        };
                        let half_width = canvas.stroke_half_width(&style);
                        for pieces in &piece_sets {
                            let piece_refs: Vec<StrokePieceRef<'_>> = pieces
                                .iter()
                                .map(|piece| StrokePieceRef {
                                    points: piece.points.as_slice(),
                                    closed: piece.closed,
                                })
                                .collect();
                            let Some(area) =
                                canvas.stroke_area_refs(&piece_refs, half_width, &style)
                            else {
                                continue;
                            };
                            canvas.stroke_masks_into(&piece_refs, &area, half_width, &style);
                            let reference =
                                brute_force_masks(&canvas, &area, pieces, half_width, &style);
                            assert!(
                                canvas.stroke_scratch.masks == reference,
                                "width {width}, join {join:?}, cap {cap:?}, miter limit {miter_limit}"
                            );
                            assert!(canvas.stroke_scratch.masks.iter().any(|mask| *mask != 0));
                            compared += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(compared, 162);
    }

    #[test]
    fn embedded_outline_uses_fractional_pixel_coverage() -> Result<(), DocsightError> {
        let mut canvas = make_test_canvas(20, 20, 1.0, 0.0, 0.0);
        let glyph = GlyphOutline {
            contours: vec![vec![
                FontPoint { x: 1.0, y: 1.0 },
                FontPoint { x: 12.0, y: 1.0 },
                FontPoint { x: 1.0, y: 12.0 },
                FontPoint { x: 1.0, y: 1.0 },
            ]],
            advance: 1000.0,
            units_per_em: 1000.0,
        };
        let mut contours = Vec::new();
        let mut pool = Vec::new();
        fill_glyph_contours(&glyph, 2.0, 16.0, 1.0, 1.0, &mut contours, &mut pool);
        let clip_arena = ClipArena::default();
        canvas.fill_polygons(
            &contours,
            Paint {
                color: Color {
                    red: 0,
                    green: 0,
                    blue: 0,
                },
                alpha: 1.0,
            },
            false,
            BlendMode::Normal,
            None,
            None,
            &[],
            &clip_arena,
        )?;
        assert!(canvas.pixels.chunks_exact(3).any(|pixel| {
            pixel[0] > 0 && pixel[0] < 255 && pixel[0] == pixel[1] && pixel[1] == pixel[2]
        }));
        Ok(())
    }

    #[test]
    fn vector_fill_uses_fractional_pixel_coverage() -> Result<(), DocsightError> {
        let mut canvas = make_test_canvas(20, 20, 1.0, 0.0, 0.0);
        let clip_arena = ClipArena::default();
        canvas.fill_path(
            &[
                PathSegment::Move(Point { x: 1.0, y: 1.0 }),
                PathSegment::Line(Point { x: 12.0, y: 1.0 }),
                PathSegment::Line(Point { x: 1.0, y: 12.0 }),
                PathSegment::Close,
            ],
            Paint {
                color: Color {
                    red: 0,
                    green: 0,
                    blue: 0,
                },
                alpha: 1.0,
            },
            false,
            BlendMode::Normal,
            None,
            None,
            &[],
            &clip_arena,
        )?;
        assert!(canvas.pixels.chunks_exact(3).any(|pixel| {
            pixel[0] > 0 && pixel[0] < 255 && pixel[0] == pixel[1] && pixel[1] == pixel[2]
        }));
        Ok(())
    }

    #[test]
    fn draw_image_applies_fill_alpha() -> Result<(), DocsightError> {
        let image = docsight_core::decode_png(&docsight_core::encode_png(1, 1, &[0, 0, 0])?)?;
        let bbox = Rect::new(0.0, 0.0, 4.0, 4.0)?;
        let matrix = Matrix {
            a: 4.0,
            b: 0.0,
            c: 0.0,
            d: 4.0,
            e: 0.0,
            f: 0.0,
        };
        let transform = PageTransform::from_box(0.0, 0.0, 4.0, 4.0, 0, 1.0);
        let mut half = make_test_canvas(4, 4, 1.0, 0.0, 0.0);
        let clip_arena = ClipArena::default();
        half.draw_image(
            &image,
            bbox,
            matrix,
            transform,
            0.5,
            BlendMode::Normal,
            None,
            &[],
            &clip_arena,
        )?;
        assert!((126..=129).contains(&half.pixels[0]));
        assert_eq!(half.pixels[0], half.pixels[1]);
        assert_eq!(half.pixels[1], half.pixels[2]);

        let mut transparent = make_test_canvas(4, 4, 1.0, 0.0, 0.0);
        transparent.draw_image(
            &image,
            bbox,
            matrix,
            transform,
            0.0,
            BlendMode::Normal,
            None,
            &[],
            &clip_arena,
        )?;
        assert!(transparent.pixels.iter().all(|channel| *channel == 255));
        Ok(())
    }

    #[test]
    fn draw_image_uses_filtered_premultiplied_upscale_area_downscale_and_exact_identity()
    -> Result<(), DocsightError> {
        let clip_arena = ClipArena::default();
        let alpha_edge = docsight_core::DecodedImage {
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 0, 0, 0],
        };
        let mut upscaled = make_test_canvas(4, 1, 1.0, 0.0, 0.0);
        upscaled.draw_image(
            &alpha_edge,
            Rect::new(0.0, 0.0, 4.0, 1.0)?,
            Matrix {
                a: 4.0,
                b: 0.0,
                c: 0.0,
                d: 1.0,
                e: 0.0,
                f: 0.0,
            },
            PageTransform::from_box(0.0, 0.0, 4.0, 1.0, 0, 1.0),
            1.0,
            BlendMode::Normal,
            None,
            &[],
            &clip_arena,
        )?;
        assert_eq!(&upscaled.pixels[0..3], &[255, 0, 0]);
        assert_eq!(&upscaled.pixels[3..6], &[255, 64, 64]);
        assert_eq!(&upscaled.pixels[6..9], &[255, 191, 191]);
        assert_eq!(&upscaled.pixels[9..12], &[255, 255, 255]);

        let weighted_src = docsight_core::DecodedImage {
            width: 3,
            height: 1,
            rgba: vec![0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255],
        };
        let mut downscaled = make_test_canvas(2, 1, 1.0, 0.0, 0.0);
        downscaled.draw_image(
            &weighted_src,
            Rect::new(0.0, 0.0, 2.0, 1.0)?,
            Matrix {
                a: 2.0,
                b: 0.0,
                c: 0.0,
                d: 1.0,
                e: 0.0,
                f: 0.0,
            },
            PageTransform::from_box(0.0, 0.0, 2.0, 1.0, 0, 1.0),
            1.0,
            BlendMode::Normal,
            None,
            &[],
            &clip_arena,
        )?;
        assert_eq!(&downscaled.pixels[0..3], &[85, 85, 85]);
        assert_eq!(&downscaled.pixels[3..6], &[255, 255, 255]);

        let mut rotated_down = make_test_canvas(1, 2, 1.0, 0.0, 0.0);
        rotated_down.draw_image(
            &weighted_src,
            Rect::new(0.0, 0.0, 1.0, 2.0)?,
            Matrix {
                a: 0.0,
                b: 2.0,
                c: -1.0,
                d: 0.0,
                e: 1.0,
                f: 0.0,
            },
            PageTransform::from_box(0.0, 0.0, 1.0, 2.0, 0, 1.0),
            1.0,
            BlendMode::Normal,
            None,
            &[],
            &clip_arena,
        )?;
        assert_eq!(&rotated_down.pixels[0..3], &[255, 255, 255]);
        assert_eq!(&rotated_down.pixels[3..6], &[85, 85, 85]);
        Ok(())
    }

    #[test]
    fn blend_row_u8_matches_exact_half_and_endpoints() {
        let mut dst = [255_u8, 255, 255, 10, 20, 30, 0, 128, 255];
        let red = Color {
            red: 255,
            green: 0,
            blue: 0,
        };
        blend_row_u8(&mut dst, red, &[128, 0, 256]);
        assert_eq!(dst, [255, 128, 128, 10, 20, 30, 255, 0, 0]);
    }

    #[test]
    fn glyph_cache_evicts_lru_entries_and_respects_byte_budget() {
        let entry_size = std::mem::size_of::<GlyphBitmap>() + 16;
        let mut cache = GlyphBitmapCache::with_max_bytes(entry_size * 2);
        let make_key = |id: u32| GlyphCacheKey {
            outline: OutlineId(id),
            scale_x_bits: 1.0_f32.to_bits(),
            scale_y_bits: 1.0_f32.to_bits(),
            sub_x: 0,
            sub_y: 0,
        };
        let make_bitmap = |fill: u8, len: usize| GlyphBitmap {
            left: 0,
            top: 0,
            width: 4,
            height: len / 4,
            alpha: vec![fill; len],
        };
        cache.insert(make_key(1), make_bitmap(1, 16));
        cache.insert(make_key(2), make_bitmap(2, 16));
        assert!(cache.get(&make_key(1)).is_some());
        cache.insert(make_key(3), make_bitmap(3, 16));
        assert!(cache.get(&make_key(2)).is_none());
        assert!(cache.get(&make_key(1)).is_some());
        assert!(cache.get(&make_key(3)).is_some());
        assert_eq!(cache.lru.current_bytes(), entry_size * 2);

        cache.insert(make_key(4), make_bitmap(4, entry_size * 3));
        assert!(cache.get(&make_key(4)).is_none());
        assert!(cache.get(&make_key(1)).is_some());
        assert!(cache.get(&make_key(3)).is_some());
    }

    #[test]
    fn oversized_and_extreme_glyph_extents_bypass_cache_without_oom() -> Result<(), DocsightError> {
        let mut scratch = FillScratch::default();
        let extreme = GlyphOutline {
            contours: vec![vec![
                FontPoint { x: 0.0, y: 0.0 },
                FontPoint { x: 1e20, y: 0.0 },
                FontPoint { x: 0.0, y: 1e20 },
                FontPoint { x: 0.0, y: 0.0 },
            ]],
            advance: 1000.0,
            units_per_em: 1000.0,
        };
        assert!(
            rasterize_glyph_bitmap(&extreme, 0.0, 0.0, 1.0, 1.0, usize::MAX, &mut scratch)
                .is_none()
        );

        let huge = GlyphOutline {
            contours: vec![vec![
                FontPoint { x: 0.0, y: 0.0 },
                FontPoint { x: 300.0, y: 0.0 },
                FontPoint { x: 300.0, y: 300.0 },
                FontPoint { x: 0.0, y: 300.0 },
                FontPoint { x: 0.0, y: 0.0 },
            ]],
            advance: 300.0,
            units_per_em: 300.0,
        };
        assert!(rasterize_glyph_bitmap(&huge, 0.0, 0.0, 1.0, 1.0, 40 * 40, &mut scratch).is_none());
        assert!(
            rasterize_glyph_bitmap(&huge, 0.0, 0.0, 1.0, 1.0, 300 * 300 - 1, &mut scratch)
                .is_none()
        );
        assert!(
            rasterize_glyph_bitmap(&huge, 0.0, 0.0, 1.0, 1.0, 300 * 300, &mut scratch).is_some()
        );

        let mut outline_arena = OutlineArena::default();
        let font_id = outline_arena.font_id("huge-font")?;
        let glyph_ref = outline_arena.intern_font_glyph(font_id, 1, || Ok(huge))?;
        let run = TextRun {
            text: "A".to_owned(),
            bbox: Rect::new(0.0, 0.0, 300.0, 300.0)?,
            baseline_x: 0.0,
            baseline_y: 300.0,
            rotation: 0,
            font_size: 300.0,
            font_name: "Huge".to_owned(),
            bold: false,
            argb: 0xff00_0000,
            stroke_argb: 0xff00_0000,
            stroke_style: StrokeStyle {
                width: 1.0,
                cap: LineCap::Butt,
                join: LineJoin::Miter,
                miter_limit: 4.0,
                dash: Vec::new(),
                dash_phase: 0.0,
            },
            render_mode: 0,
            mirrored_x: false,
            source_offset: 0,
            source_length: 1,
            clips: Default::default(),
            glyphs: vec![glyph_ref],
            visual_issues: Vec::new(),
            type3_rendered: false,
            blend_mode: BlendMode::Normal,
            soft_mask: None,
            fill_pattern: None,
            stroke_pattern: None,
            text_angle_deg: 0.0,
            artifact_watermark_group: None,
        };
        let mut canvas = make_test_canvas(40, 40, 1.0, 0.0, 0.0);
        let clip_arena = ClipArena::default();
        canvas.draw_text(&run, &clip_arena, &outline_arena, None, None, None)?;
        assert!(canvas.glyph_cache.lru.is_empty());
        assert!(canvas.pixels.contains(&0));

        let bitmap = GlyphBitmap {
            left: 0,
            top: 0,
            width: 2,
            height: 2,
            alpha: vec![16; 4],
        };
        let mut alpha_row = Vec::new();
        blit_glyph_bitmap(
            &mut canvas.pixels,
            canvas.width,
            canvas.band_y0,
            canvas.band_h,
            i32::MIN,
            i32::MIN,
            &bitmap,
            Color {
                red: 0,
                green: 0,
                blue: 0,
            },
            256,
            &mut alpha_row,
        );
        Ok(())
    }

    #[test]
    fn viewport_culling_matches_full_page_crop_pixels_exactly() -> Result<(), DocsightError> {
        let page = Rect::new(0.0, 0.0, 200.0, 160.0)?;
        let crop = Rect::new(40.0, 30.0, 120.0, 110.0)?;
        let mut outline_arena = OutlineArena::default();
        let font_id = outline_arena.font_id("sample-font")?;
        let glyph_ref = outline_arena.intern_font_glyph(font_id, 65, || {
            Ok(GlyphOutline {
                contours: vec![vec![
                    FontPoint { x: 100.0, y: 0.0 },
                    FontPoint { x: 400.0, y: 700.0 },
                    FontPoint { x: 700.0, y: 0.0 },
                    FontPoint { x: 100.0, y: 0.0 },
                ]],
                advance: 800.0,
                units_per_em: 1000.0,
            })
        })?;
        let style = StrokeStyle {
            width: 3.0,
            cap: LineCap::Square,
            join: LineJoin::Miter,
            miter_limit: 4.0,
            dash: vec![],
            dash_phase: 0.0,
        };
        let text_runs = vec![
            TextRun {
                text: "AA".to_owned(),
                bbox: Rect::new(50.0, 50.0, 90.0, 70.0)?,
                baseline_x: 50.0,
                baseline_y: 66.0,
                rotation: 0,
                font_size: 20.0,
                font_name: "Sample".to_owned(),
                bold: false,
                argb: 0xff10_2030,
                stroke_argb: 0xff00_0000,
                stroke_style: style.clone(),
                render_mode: 0,
                mirrored_x: false,
                source_offset: 0,
                source_length: 2,
                clips: Default::default(),
                glyphs: vec![glyph_ref, glyph_ref],
                visual_issues: Vec::new(),
                type3_rendered: false,
                blend_mode: BlendMode::Normal,
                soft_mask: None,
                fill_pattern: None,
                stroke_pattern: None,
                text_angle_deg: 0.0,
                artifact_watermark_group: None,
            },
            TextRun {
                text: "AA".to_owned(),
                bbox: Rect::new(160.0, 135.0, 195.0, 155.0)?,
                baseline_x: 160.0,
                baseline_y: 151.0,
                rotation: 0,
                font_size: 16.0,
                font_name: "Sample".to_owned(),
                bold: false,
                argb: 0xff40_1010,
                stroke_argb: 0xff00_0000,
                stroke_style: style.clone(),
                render_mode: 0,
                mirrored_x: false,
                source_offset: 2,
                source_length: 2,
                clips: Default::default(),
                glyphs: vec![glyph_ref, glyph_ref],
                visual_issues: Vec::new(),
                type3_rendered: false,
                blend_mode: BlendMode::Normal,
                soft_mask: None,
                fill_pattern: None,
                stroke_pattern: None,
                text_angle_deg: 0.0,
                artifact_watermark_group: None,
            },
        ];
        let image = std::sync::Arc::new(docsight_core::decode_png(&docsight_core::encode_png(
            4,
            4,
            &[0_u8; 4 * 4 * 3],
        )?)?);
        let commands = vec![
            DisplayCommand::Fill {
                path: vec![
                    PathSegment::Move(Point { x: 5.0, y: 5.0 }),
                    PathSegment::Line(Point { x: 25.0, y: 5.0 }),
                    PathSegment::Line(Point { x: 25.0, y: 20.0 }),
                    PathSegment::Close,
                ],
                paint: Paint {
                    color: Color {
                        red: 220,
                        green: 40,
                        blue: 40,
                    },
                    alpha: 1.0,
                },
                even_odd: false,
                blend_mode: BlendMode::Normal,
                soft_mask: None,
                pattern: None,
                clips: Default::default(),
                visual_issues: Vec::new(),
            },
            DisplayCommand::Fill {
                path: vec![
                    PathSegment::Move(Point { x: 30.0, y: 40.0 }),
                    PathSegment::Cubic(
                        Point { x: 70.0, y: 20.0 },
                        Point { x: 100.0, y: 120.0 },
                        Point { x: 140.0, y: 90.0 },
                    ),
                    PathSegment::Line(Point { x: 140.0, y: 120.0 }),
                    PathSegment::Line(Point { x: 30.0, y: 120.0 }),
                    PathSegment::Close,
                ],
                paint: Paint {
                    color: Color {
                        red: 20,
                        green: 130,
                        blue: 180,
                    },
                    alpha: 0.75,
                },
                even_odd: false,
                blend_mode: BlendMode::Normal,
                soft_mask: None,
                pattern: None,
                clips: Default::default(),
                visual_issues: Vec::new(),
            },
            DisplayCommand::Stroke {
                path: vec![
                    PathSegment::Move(Point { x: 150.0, y: 10.0 }),
                    PathSegment::Line(Point { x: 190.0, y: 25.0 }),
                ],
                paint: Paint {
                    color: Color {
                        red: 10,
                        green: 10,
                        blue: 10,
                    },
                    alpha: 1.0,
                },
                style: style.clone(),
                blend_mode: BlendMode::Normal,
                soft_mask: None,
                pattern: None,
                clips: Default::default(),
                visual_issues: Vec::new(),
            },
            DisplayCommand::Stroke {
                path: vec![
                    PathSegment::Move(Point { x: 35.0, y: 35.0 }),
                    PathSegment::Line(Point { x: 115.0, y: 80.0 }),
                    PathSegment::Line(Point { x: 70.0, y: 115.0 }),
                ],
                paint: Paint {
                    color: Color {
                        red: 90,
                        green: 20,
                        blue: 150,
                    },
                    alpha: 1.0,
                },
                style,
                blend_mode: BlendMode::Normal,
                soft_mask: None,
                pattern: None,
                clips: Default::default(),
                visual_issues: Vec::new(),
            },
            DisplayCommand::Image {
                image: Some(std::sync::Arc::clone(&image)),
                width: 4,
                height: 4,
                bbox: Rect::new(150.0, 130.0, 170.0, 150.0)?,
                resource_name: "Off".to_owned(),
                matrix: Matrix {
                    a: 20.0,
                    b: 0.0,
                    c: 0.0,
                    d: 20.0,
                    e: 150.0,
                    f: 10.0,
                },
                page_transform: PageTransform::from_box(0.0, 0.0, 200.0, 160.0, 0, 1.0),
                fill_alpha: 1.0,
                blend_mode: BlendMode::Normal,
                soft_mask: None,
                clips: Default::default(),
                visual_issues: Vec::new(),
            },
            DisplayCommand::Image {
                image: Some(image),
                width: 4,
                height: 4,
                bbox: Rect::new(90.0, 40.0, 110.0, 60.0)?,
                resource_name: "On".to_owned(),
                matrix: Matrix {
                    a: 20.0,
                    b: 0.0,
                    c: 0.0,
                    d: 20.0,
                    e: 90.0,
                    f: 100.0,
                },
                page_transform: PageTransform::from_box(0.0, 0.0, 200.0, 160.0, 0, 1.0),
                fill_alpha: 1.0,
                blend_mode: BlendMode::Normal,
                soft_mask: None,
                clips: Default::default(),
                visual_issues: Vec::new(),
            },
            DisplayCommand::Text(0),
            DisplayCommand::Text(1),
        ];
        let clip_arena = ClipArena::default();
        let full = rasterize(
            &commands,
            &text_runs,
            &clip_arena,
            &outline_arena,
            page,
            page,
            72,
            false,
        )?;
        let cropped = rasterize(
            &commands,
            &text_runs,
            &clip_arena,
            &outline_arena,
            page,
            crop,
            72,
            false,
        )?;
        assert_eq!(full.culled_commands, 0);
        assert_eq!(cropped.culled_commands, 4);
        assert_eq!((cropped.width, cropped.height), (80, 80));
        for y in 0..80_usize {
            let full_start = ((y + 30) * full.width as usize + 40) * 3;
            let crop_start = y * cropped.width as usize * 3;
            assert_eq!(
                &cropped.pixels[crop_start..crop_start + 80 * 3],
                &full.pixels[full_start..full_start + 80 * 3],
                "row={y}"
            );
        }
        Ok(())
    }

    #[test]
    fn band_rasterizer_matches_full_canvas_and_bounds_stroke_scratch_mask()
    -> Result<(), DocsightError> {
        let page = Rect::new(0.0, 0.0, 120.0, 600.0)?;
        let commands = vec![
            DisplayCommand::Fill {
                path: vec![
                    PathSegment::Move(Point { x: 10.0, y: 20.0 }),
                    PathSegment::Line(Point { x: 110.0, y: 250.0 }),
                    PathSegment::Line(Point { x: 20.0, y: 580.0 }),
                    PathSegment::Close,
                ],
                paint: Paint {
                    color: Color {
                        red: 30,
                        green: 120,
                        blue: 200,
                    },
                    alpha: 0.6,
                },
                even_odd: false,
                blend_mode: BlendMode::Normal,
                soft_mask: None,
                pattern: None,
                clips: Default::default(),
                visual_issues: Vec::new(),
            },
            DisplayCommand::Stroke {
                path: vec![
                    PathSegment::Move(Point { x: 2.0, y: 2.0 }),
                    PathSegment::Line(Point { x: 118.0, y: 598.0 }),
                ],
                paint: Paint {
                    color: Color {
                        red: 200,
                        green: 30,
                        blue: 40,
                    },
                    alpha: 1.0,
                },
                style: StrokeStyle {
                    width: 4.0,
                    cap: LineCap::Round,
                    join: LineJoin::Round,
                    miter_limit: 4.0,
                    dash: vec![],
                    dash_phase: 0.0,
                },
                blend_mode: BlendMode::Normal,
                soft_mask: None,
                pattern: None,
                clips: Default::default(),
                visual_issues: Vec::new(),
            },
        ];
        let clip_arena = ClipArena::default();
        let outline_arena = OutlineArena::default();
        let shading_arena = ShadingArena::default();
        let pattern_arena = PatternArena::default();
        let soft_mask_arena = SoftMaskArena::default();
        let mut full_rast = PdfBandRasterizer::new(
            &commands,
            &[],
            &[],
            &[],
            &clip_arena,
            &outline_arena,
            &shading_arena,
            &pattern_arena,
            &soft_mask_arena,
            page,
            page,
            72,
            MAX_RASTER_PIXELS,
            usize::MAX,
            600,
        )?;
        let full_pixels = full_rast.render_band(0, 600)?.to_vec();

        let band_h = 64_u32;
        let mut banded = PdfBandRasterizer::new(
            &commands,
            &[],
            &[],
            &[],
            &clip_arena,
            &outline_arena,
            &shading_arena,
            &pattern_arena,
            &soft_mask_arena,
            page,
            page,
            72,
            MAX_RASTER_PIXELS,
            usize::MAX,
            band_h,
        )?;
        let mut stitched = Vec::with_capacity(full_pixels.len());
        let mut y0 = 0_u32;
        while y0 < 600 {
            let active_h = band_h.min(600 - y0);
            let band = banded.render_band(y0, active_h)?;
            stitched.extend_from_slice(band);
            assert!(
                banded.canvas.stroke_scratch.masks.len() <= (120 * band_h) as usize,
                "stroke mask exceeded band area: {}",
                banded.canvas.stroke_scratch.masks.len()
            );
            y0 += active_h;
        }
        assert_eq!(stitched, full_pixels);

        let png_out = Vec::new();
        let (w, h, png_out) = rasterize_to_png_writer_with_budget(
            &commands,
            &[],
            &[],
            &[],
            &clip_arena,
            &outline_arena,
            &shading_arena,
            &pattern_arena,
            &soft_mask_arena,
            page,
            page,
            72,
            MAX_RASTER_PIXELS,
            usize::MAX,
            band_h,
            png_out,
        )?;
        assert_eq!((w, h), (120, 600));
        assert_eq!(png_out, docsight_core::encode_png(120, 600, &full_pixels)?);
        Ok(())
    }

    #[test]
    fn pattern_and_mask_caches_evict_lru_trim_and_allow_oversized_tile() -> Result<(), DocsightError>
    {
        let mut pattern_arena = PatternArena::default();
        let make_pat = |arena: &mut PatternArena, red: u8| {
            arena.push(PatternEntry::Tiled(crate::graphics::TiledPattern {
                bbox: [0.0, 0.0, 10.0, 10.0],
                x_step: 10.0,
                y_step: 10.0,
                matrix: Matrix::identity(),
                page_transform: PageTransform::from_box(0.0, 0.0, 40.0, 40.0, 0, 1.0),
                commands: vec![DisplayCommand::Fill {
                    path: vec![
                        PathSegment::Move(Point { x: 0.0, y: 0.0 }),
                        PathSegment::Line(Point { x: 10.0, y: 0.0 }),
                        PathSegment::Line(Point { x: 10.0, y: 10.0 }),
                        PathSegment::Line(Point { x: 0.0, y: 10.0 }),
                        PathSegment::Close,
                    ],
                    paint: Paint {
                        color: Color {
                            red,
                            green: 0,
                            blue: 0,
                        },
                        alpha: 1.0,
                    },
                    even_odd: false,
                    blend_mode: BlendMode::Normal,
                    soft_mask: None,
                    pattern: None,
                    clips: Default::default(),
                    visual_issues: Vec::new(),
                }],
                text_runs: Vec::new(),
            }))
        };
        let p0 = make_pat(&mut pattern_arena, 200)?;
        let p1 = make_pat(&mut pattern_arena, 100)?;
        let clip_arena = ClipArena::default();
        let outline_arena = OutlineArena::default();
        let shading_arena = ShadingArena::default();
        let mut soft_mask_arena = SoftMaskArena::default();
        let m0 = soft_mask_arena.push(crate::graphics::SoftMaskSpec {
            subtype: SoftMaskSubtype::Alpha,
            backdrop_rgb: [0, 0, 0],
            transfer: None,
            commands: Vec::new(),
            text_runs: Vec::new(),
        })?;
        let single_tile_bytes = 400_usize.saturating_add(std::mem::size_of::<TileBuffer>());
        let page = Rect::new(0.0, 0.0, 20.0, 20.0)?;
        let mut rast = PdfBandRasterizer::new(
            &[],
            &[],
            &[],
            &[],
            &clip_arena,
            &outline_arena,
            &shading_arena,
            &pattern_arena,
            &soft_mask_arena,
            page,
            page,
            72,
            MAX_RASTER_PIXELS,
            single_tile_bytes,
            20,
        )?;
        let ctx = RenderContext {
            clip_arena: &clip_arena,
            outline_arena: &outline_arena,
            shading_arena: &shading_arena,
            pattern_arena: &pattern_arena,
            soft_mask_arena: &soft_mask_arena,
            max_raster_pixels: MAX_RASTER_PIXELS,
        };
        let _ = ensure_pattern_sampler(p0, ctx, 1.0, &mut rast.caches, 0)?;
        assert_eq!(rast.caches.pattern_cache.len(), 1);
        assert_eq!(rast.glyph_cache_bytes(), single_tile_bytes);
        let _ = ensure_pattern_sampler(p1, ctx, 1.0, &mut rast.caches, 0)?;
        assert_eq!(rast.caches.pattern_cache.len(), 1);
        assert_eq!(rast.caches.pattern_cache.evictions(), 1);
        assert_eq!(rast.glyph_cache_bytes(), single_tile_bytes);
        let freed = rast.trim_caches_to_fraction(0.0);
        assert_eq!(freed, single_tile_bytes);
        assert_eq!(rast.glyph_cache_bytes(), 0);

        let mut tiny = PdfBandRasterizer::new(
            &[],
            &[],
            &[],
            &[],
            &clip_arena,
            &outline_arena,
            &shading_arena,
            &pattern_arena,
            &soft_mask_arena,
            page,
            page,
            72,
            MAX_RASTER_PIXELS,
            64,
            20,
        )?;
        let sampler = ensure_pattern_sampler(p0, ctx, 1.0, &mut tiny.caches, 0)?;
        let PatternSampler::Tiled(tile) = sampler else {
            return Err(DocsightError::BackendFailure {
                backend: "docsight-pdf".to_owned(),
                message: "expected tiled pattern sampler".to_owned(),
            });
        };
        assert_eq!((tile.width, tile.height), (10, 10));
        assert_eq!(tiny.caches.pattern_cache.len(), 0);
        assert_eq!(tiny.glyph_cache_bytes(), 0);
        let mask = ensure_soft_mask(m0, ctx, 20, 0, 20, 1.0, 72, 0.0, 0.0, &mut tiny.caches, 0)?;
        assert_eq!(mask.len(), 400);
        assert_eq!(tiny.caches.mask_cache.len(), 0);
        Ok(())
    }
}
