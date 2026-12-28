use crate::CachedGlyphBitmap;
use docsight_core::DocsightError;
use std::sync::Arc;

const FLATNESS_TOLERANCE_PX: f64 = 0.05;
const QUAD_FLATNESS_LIMIT_SQ: f64 = FLATNESS_TOLERANCE_PX * FLATNESS_TOLERANCE_PX;
const CUBIC_FLATNESS_LIMIT_SQ: f64 = 16.0 * FLATNESS_TOLERANCE_PX * FLATNESS_TOLERANCE_PX;
const MAX_CURVE_SUBDIVISION_DEPTH: u8 = 12;
const RASTER_BAND_ROWS: usize = 64;

#[derive(Clone, Copy, Debug)]
struct Point {
    x: f64,
    y: f64,
}

#[derive(Clone, Copy, Debug)]
struct Segment {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

struct OutlineCollector {
    scale: f64,
    segments: Vec<Segment>,
    contour_start: Option<Point>,
    current: Option<Point>,
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
    has_points: bool,
    invalid_coord: bool,
}

impl OutlineCollector {
    fn new(scale: f64) -> Self {
        Self {
            scale,
            segments: Vec::new(),
            contour_start: None,
            current: None,
            min_x: f64::INFINITY,
            min_y: f64::INFINITY,
            max_x: f64::NEG_INFINITY,
            max_y: f64::NEG_INFINITY,
            has_points: false,
            invalid_coord: false,
        }
    }

    fn scale_point(&mut self, x: f32, y: f32) -> Option<Point> {
        let sx = f64::from(x) * self.scale;
        let sy = f64::from(y) * self.scale;
        if !sx.is_finite() || !sy.is_finite() {
            self.invalid_coord = true;
            return None;
        }
        Some(Point { x: sx, y: sy })
    }

    fn include_point(&mut self, point: Point) {
        if !self.has_points {
            self.min_x = point.x;
            self.min_y = point.y;
            self.max_x = point.x;
            self.max_y = point.y;
            self.has_points = true;
        } else {
            if point.x < self.min_x {
                self.min_x = point.x;
            }
            if point.y < self.min_y {
                self.min_y = point.y;
            }
            if point.x > self.max_x {
                self.max_x = point.x;
            }
            if point.y > self.max_y {
                self.max_y = point.y;
            }
        }
    }

    fn emit_segment(&mut self, from: Point, to: Point) {
        self.include_point(from);
        self.include_point(to);
        if from.y != to.y {
            self.segments.push(Segment {
                x0: from.x,
                y0: from.y,
                x1: to.x,
                y1: to.y,
            });
        }
    }

    fn close_open_contour(&mut self) {
        if let (Some(start), Some(current)) = (self.contour_start.take(), self.current.take())
            && (current.x != start.x || current.y != start.y)
        {
            self.emit_segment(current, start);
        }
    }

    fn flatten_quad(&mut self, p0: Point, p1: Point, p2: Point, depth: u8) {
        let dx = (p0.x - 2.0 * p1.x + p2.x) * 0.25;
        let dy = (p0.y - 2.0 * p1.y + p2.y) * 0.25;
        if depth >= MAX_CURVE_SUBDIVISION_DEPTH || (dx * dx + dy * dy) <= QUAD_FLATNESS_LIMIT_SQ {
            self.emit_segment(p0, p2);
            return;
        }
        let p01 = midpoint(p0, p1);
        let p12 = midpoint(p1, p2);
        let p012 = midpoint(p01, p12);
        let next_depth = depth + 1;
        self.flatten_quad(p0, p01, p012, next_depth);
        self.flatten_quad(p012, p12, p2, next_depth);
    }

    fn flatten_cubic(&mut self, p0: Point, p1: Point, p2: Point, p3: Point, depth: u8) {
        let d1x = 3.0 * p1.x - 2.0 * p0.x - p3.x;
        let d1y = 3.0 * p1.y - 2.0 * p0.y - p3.y;
        let d2x = 3.0 * p2.x - p0.x - 2.0 * p3.x;
        let d2y = 3.0 * p2.y - p0.y - 2.0 * p3.y;
        let err_sq = (d1x * d1x + d1y * d1y).max(d2x * d2x + d2y * d2y);
        if depth >= MAX_CURVE_SUBDIVISION_DEPTH || err_sq <= CUBIC_FLATNESS_LIMIT_SQ {
            self.emit_segment(p0, p3);
            return;
        }
        let p01 = midpoint(p0, p1);
        let p12 = midpoint(p1, p2);
        let p23 = midpoint(p2, p3);
        let p012 = midpoint(p01, p12);
        let p123 = midpoint(p12, p23);
        let p0123 = midpoint(p012, p123);
        let next_depth = depth + 1;
        self.flatten_cubic(p0, p01, p012, p0123, next_depth);
        self.flatten_cubic(p0123, p123, p23, p3, next_depth);
    }

    fn finish(&mut self) {
        self.close_open_contour();
    }
}

impl rustybuzz::ttf_parser::OutlineBuilder for OutlineCollector {
    fn move_to(&mut self, x: f32, y: f32) {
        self.close_open_contour();
        if let Some(point) = self.scale_point(x, y) {
            self.contour_start = Some(point);
            self.current = Some(point);
        }
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let Some(to) = self.scale_point(x, y) else {
            return;
        };
        if let Some(from) = self.current {
            self.emit_segment(from, to);
            self.current = Some(to);
        } else {
            self.contour_start = Some(to);
            self.current = Some(to);
        }
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (Some(p1), Some(p2)) = (self.scale_point(x1, y1), self.scale_point(x, y)) else {
            return;
        };
        if let Some(p0) = self.current {
            self.flatten_quad(p0, p1, p2, 0);
            self.current = Some(p2);
        } else {
            self.contour_start = Some(p2);
            self.current = Some(p2);
        }
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (Some(p1), Some(p2), Some(p3)) = (
            self.scale_point(x1, y1),
            self.scale_point(x2, y2),
            self.scale_point(x, y),
        ) else {
            return;
        };
        if let Some(p0) = self.current {
            self.flatten_cubic(p0, p1, p2, p3, 0);
            self.current = Some(p3);
        } else {
            self.contour_start = Some(p3);
            self.current = Some(p3);
        }
    }

    fn close(&mut self) {
        self.close_open_contour();
    }
}

fn midpoint(a: Point, b: Point) -> Point {
    Point {
        x: (a.x + b.x) * 0.5,
        y: (a.y + b.y) * 0.5,
    }
}

fn empty_bitmap() -> CachedGlyphBitmap {
    CachedGlyphBitmap {
        width: 0,
        height: 0,
        left: 0,
        bottom: 0,
        coverage: Arc::from([]),
    }
}

fn font_error(message: impl Into<String>) -> DocsightError {
    DocsightError::BackendFailure {
        backend: "docsight-fonts".to_owned(),
        message: message.into(),
    }
}

fn checked_bound_i32(value: f64, max_raster_pixels: Option<u64>) -> Result<i32, DocsightError> {
    if !value.is_finite() || value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
        return Err(DocsightError::ResourceLimit {
            resource: "glyph raster pixels".to_owned(),
            limit: max_raster_pixels.unwrap_or(u64::MAX),
        });
    }
    Ok(value as i32)
}

pub(crate) fn rasterize_glyph(
    bytes: &[u8],
    glyph_id: u16,
    pixels_per_em: f32,
    units_per_em: f32,
    max_raster_pixels: Option<u64>,
    max_memory_bytes: Option<u64>,
) -> Result<CachedGlyphBitmap, DocsightError> {
    if !pixels_per_em.is_finite() || pixels_per_em < 0.0 {
        return Err(font_error(
            "glyph raster size must be finite and non-negative",
        ));
    }
    if !units_per_em.is_finite() || units_per_em <= 0.0 {
        return Err(font_error("font has invalid units per em"));
    }
    if pixels_per_em == 0.0 {
        return Ok(empty_bitmap());
    }
    let scale = f64::from(pixels_per_em) / f64::from(units_per_em);
    if !scale.is_finite() || scale <= 0.0 {
        return Err(font_error("glyph raster scale is not finite"));
    }
    let face = rustybuzz::ttf_parser::Face::parse(bytes, 0)
        .map_err(|_| font_error("validated font could not be reopened"))?;
    let mut collector = OutlineCollector::new(scale);
    if face
        .outline_glyph(rustybuzz::ttf_parser::GlyphId(glyph_id), &mut collector)
        .is_none()
    {
        return Ok(empty_bitmap());
    }
    collector.finish();
    rasterize_collector(&collector, max_raster_pixels, max_memory_bytes)
}

fn rasterize_collector(
    collector: &OutlineCollector,
    max_raster_pixels: Option<u64>,
    max_memory_bytes: Option<u64>,
) -> Result<CachedGlyphBitmap, DocsightError> {
    if collector.invalid_coord {
        return Err(font_error("glyph outline contains non-finite coordinates"));
    }
    if collector.segments.is_empty() || !collector.has_points {
        return Ok(empty_bitmap());
    }

    let left = checked_bound_i32(collector.min_x.floor(), max_raster_pixels)?;
    let bottom = checked_bound_i32(collector.min_y.floor(), max_raster_pixels)?;
    let right = checked_bound_i32(collector.max_x.ceil(), max_raster_pixels)?;
    let top = checked_bound_i32(collector.max_y.ceil(), max_raster_pixels)?;

    let width_i64 = i64::from(right) - i64::from(left);
    let height_i64 = i64::from(top) - i64::from(bottom);
    if width_i64 <= 0 || height_i64 <= 0 {
        return Ok(empty_bitmap());
    }

    let width = usize::try_from(width_i64).map_err(|_| DocsightError::ResourceLimit {
        resource: "glyph raster pixels".to_owned(),
        limit: max_raster_pixels.unwrap_or(u64::MAX),
    })?;
    let height = usize::try_from(height_i64).map_err(|_| DocsightError::ResourceLimit {
        resource: "glyph raster pixels".to_owned(),
        limit: max_raster_pixels.unwrap_or(u64::MAX),
    })?;
    let pixels_u64 =
        (width as u64)
            .checked_mul(height as u64)
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "glyph raster pixels".to_owned(),
                limit: max_raster_pixels.unwrap_or(u64::MAX),
            })?;
    if let Some(limit) = max_raster_pixels
        && pixels_u64 > limit
    {
        return Err(DocsightError::ResourceLimit {
            resource: "glyph raster pixels".to_owned(),
            limit,
        });
    }
    let pixels = usize::try_from(pixels_u64).map_err(|_| DocsightError::ResourceLimit {
        resource: "glyph raster pixels".to_owned(),
        limit: max_raster_pixels.unwrap_or(u64::MAX),
    })?;

    let band_rows = height.min(RASTER_BAND_ROWS);
    let stride = width
        .checked_add(1)
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "glyph raster bytes".to_owned(),
            limit: max_memory_bytes.unwrap_or(u64::MAX),
        })?;
    let delta_len = stride
        .checked_mul(band_rows)
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "glyph raster bytes".to_owned(),
            limit: max_memory_bytes.unwrap_or(u64::MAX),
        })?;
    let delta_bytes = (delta_len as u64)
        .checked_mul(std::mem::size_of::<f64>() as u64)
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "glyph raster bytes".to_owned(),
            limit: max_memory_bytes.unwrap_or(u64::MAX),
        })?;
    let required_bytes =
        pixels_u64
            .checked_add(delta_bytes)
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "glyph raster bytes".to_owned(),
                limit: max_memory_bytes.unwrap_or(u64::MAX),
            })?;
    if let Some(limit) = max_memory_bytes
        && required_bytes > limit
    {
        return Err(DocsightError::ResourceLimit {
            resource: "glyph raster bytes".to_owned(),
            limit,
        });
    }

    let mut coverage = Vec::new();
    coverage
        .try_reserve_exact(pixels)
        .map_err(|_| DocsightError::ResourceLimit {
            resource: "glyph raster bytes".to_owned(),
            limit: max_memory_bytes.unwrap_or(required_bytes),
        })?;
    coverage.resize(pixels, 0_u8);

    let mut delta = Vec::new();
    delta
        .try_reserve_exact(delta_len)
        .map_err(|_| DocsightError::ResourceLimit {
            resource: "glyph raster bytes".to_owned(),
            limit: max_memory_bytes.unwrap_or(required_bytes),
        })?;
    delta.resize(delta_len, 0.0_f64);

    let origin_x = f64::from(left);
    let top_y = f64::from(top);
    let width_f = width as f64;
    let height_f = height as f64;

    let mut band_start = 0_usize;
    while band_start < height {
        let band_end = (band_start + band_rows).min(height);
        let active_rows = band_end - band_start;
        delta[..active_rows * stride].fill(0.0);

        for segment in &collector.segments {
            let x0 = (segment.x0 - origin_x).clamp(0.0, width_f);
            let y0 = (top_y - segment.y0).clamp(0.0, height_f);
            let x1 = (segment.x1 - origin_x).clamp(0.0, width_f);
            let y1 = (top_y - segment.y1).clamp(0.0, height_f);
            if y0 == y1 {
                continue;
            }
            let (xa, ya, xb, yb, dir) = if y1 > y0 {
                (x0, y0, x1, y1, 1.0_f64)
            } else {
                (x1, y1, x0, y0, -1.0_f64)
            };
            let first_row = (ya.floor() as usize).min(height - 1);
            let last_row = ((yb.ceil() as usize).saturating_sub(1)).min(height - 1);
            if last_row < band_start || first_row >= band_end {
                continue;
            }
            let row_lo = first_row.max(band_start);
            let row_hi = last_row.min(band_end - 1);
            let dx_dy = (xb - xa) / (yb - ya);
            for row in row_lo..=row_hi {
                let ry0 = ya.max(row as f64);
                let ry1 = yb.min((row + 1) as f64);
                let dy = ry1 - ry0;
                if dy <= 0.0 {
                    continue;
                }
                let rx0 = if ry0 == ya {
                    xa
                } else {
                    (xa + (ry0 - ya) * dx_dy).clamp(0.0, width_f)
                };
                let rx1 = if ry1 == yb {
                    xb
                } else {
                    (xa + (ry1 - ya) * dx_dy).clamp(0.0, width_f)
                };
                let sdy = dir * dy;
                let x_lo = rx0.min(rx1);
                let x_hi = rx0.max(rx1);
                if x_lo >= width_f {
                    continue;
                }
                let row_delta = &mut delta[(row - band_start) * stride..][..stride];
                let c_lo = (x_lo.floor() as usize).min(width - 1);
                let c_hi = if x_hi <= x_lo {
                    c_lo
                } else {
                    ((x_hi.ceil() as usize).saturating_sub(1)).min(width - 1)
                };
                if c_lo == c_hi {
                    let area = sdy * ((c_lo as f64 + 1.0) - 0.5 * (rx0 + rx1));
                    row_delta[c_lo] += area;
                    row_delta[c_lo + 1] += sdy - area;
                } else {
                    let inv_dx = 1.0 / (x_hi - x_lo);
                    let mut prev_t = 0.0_f64;
                    for col in c_lo..=c_hi {
                        let cx0 = if col == c_lo { x_lo } else { col as f64 };
                        let cx1 = if col == c_hi { x_hi } else { (col + 1) as f64 };
                        let next_t = if col == c_hi {
                            1.0
                        } else {
                            ((cx1 - x_lo) * inv_dx).clamp(prev_t, 1.0)
                        };
                        let c_sdy = sdy * (next_t - prev_t);
                        prev_t = next_t;
                        let area = c_sdy * ((col as f64 + 1.0) - 0.5 * (cx0 + cx1));
                        row_delta[col] += area;
                        row_delta[col + 1] += c_sdy - area;
                    }
                }
            }
        }

        for local_row in 0..active_rows {
            let row_delta = &delta[local_row * stride..][..width];
            let dst = &mut coverage[(band_start + local_row) * width..][..width];
            let mut acc = 0.0_f64;
            for col in 0..width {
                acc += row_delta[col];
                let alpha = acc.abs().min(1.0);
                dst[col] = (alpha * 255.0 + 0.5).floor() as u8;
            }
        }

        band_start = band_end;
    }

    Ok(CachedGlyphBitmap {
        width,
        height,
        left,
        bottom,
        coverage: Arc::from(coverage),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DEFAULT_FAMILY, FontBook};
    use rustybuzz::ttf_parser::OutlineBuilder as _;

    #[test]
    fn unit_square_and_subpixel_rectangle_produce_exact_coverage() -> Result<(), DocsightError> {
        let mut full = OutlineCollector::new(1.0);
        full.move_to(2.0, 3.0);
        full.line_to(5.0, 3.0);
        full.line_to(5.0, 7.0);
        full.line_to(2.0, 7.0);
        full.close();
        full.finish();
        let bmp = rasterize_collector(&full, None, None)?;
        assert_eq!((bmp.left, bmp.bottom, bmp.width, bmp.height), (2, 3, 3, 4));
        assert!(bmp.coverage.iter().all(|&value| value == 255));

        let mut half = OutlineCollector::new(1.0);
        half.move_to(0.25, 0.0);
        half.line_to(0.75, 0.0);
        half.line_to(0.75, 1.0);
        half.line_to(0.25, 1.0);
        half.close();
        half.finish();
        let half_bmp = rasterize_collector(&half, None, None)?;
        assert_eq!(
            (
                half_bmp.left,
                half_bmp.bottom,
                half_bmp.width,
                half_bmp.height
            ),
            (0, 0, 1, 1)
        );
        assert_eq!(half_bmp.coverage.as_ref(), &[128]);
        Ok(())
    }

    #[test]
    fn diagonal_triangle_and_nested_hole_compute_exact_analytical_area() -> Result<(), DocsightError>
    {
        let mut triangle = OutlineCollector::new(1.0);
        triangle.move_to(0.0, 0.0);
        triangle.line_to(2.0, 0.0);
        triangle.line_to(0.0, 1.0);
        triangle.close();
        triangle.finish();
        let tri_bmp = rasterize_collector(&triangle, None, None)?;
        assert_eq!((tri_bmp.width, tri_bmp.height), (2, 1));
        assert_eq!(tri_bmp.coverage.as_ref(), &[191, 64]);

        let mut ring = OutlineCollector::new(1.0);
        ring.move_to(0.0, 0.0);
        ring.line_to(4.0, 0.0);
        ring.line_to(4.0, 4.0);
        ring.line_to(0.0, 4.0);
        ring.close();
        ring.move_to(1.0, 1.0);
        ring.line_to(1.0, 3.0);
        ring.line_to(3.0, 3.0);
        ring.line_to(3.0, 1.0);
        ring.close();
        ring.finish();
        let ring_bmp = rasterize_collector(&ring, None, None)?;
        assert_eq!((ring_bmp.width, ring_bmp.height), (4, 4));
        for row in 0..4 {
            for col in 0..4 {
                let expected = if (1..=2).contains(&row) && (1..=2).contains(&col) {
                    0
                } else {
                    255
                };
                assert_eq!(ring_bmp.coverage[row * 4 + col], expected);
            }
        }
        Ok(())
    }

    #[test]
    fn quadratic_and_cubic_beziers_rasterize_smoothly_across_bands() -> Result<(), DocsightError> {
        let mut quad = OutlineCollector::new(1.0);
        quad.move_to(0.0, 0.0);
        quad.quad_to(10.0, 20.0, 20.0, 0.0);
        quad.close();
        quad.finish();
        let quad_bmp = rasterize_collector(&quad, None, None)?;
        assert!(quad_bmp.width == 20 && quad_bmp.height >= 10);
        assert!(quad_bmp.coverage.contains(&255));
        assert!(quad_bmp.coverage.iter().any(|&a| a > 0 && a < 255));

        let mut cubic = OutlineCollector::new(1.0);
        cubic.move_to(0.0, 0.0);
        cubic.curve_to(0.0, 96.0, 80.0, 96.0, 80.0, 0.0);
        cubic.close();
        cubic.finish();
        let cubic_bmp = rasterize_collector(&cubic, None, None)?;
        assert!(cubic_bmp.height > RASTER_BAND_ROWS);
        assert!(cubic_bmp.coverage.contains(&255));
        assert!(cubic_bmp.coverage.iter().any(|&a| a > 0 && a < 255));
        Ok(())
    }

    #[test]
    fn bundled_glyphs_preserve_counters_diacritics_limits_and_determinism()
    -> Result<(), DocsightError> {
        let book = FontBook::normalized()?;
        let face = book.resolve(DEFAULT_FAMILY, false, false)?;
        let shaped = face.shape("O8Bé ", 24.0)?;
        let raster = face.rasterizer()?;

        let o_bmp = raster.rasterize_cached(shaped.glyphs[0].id, 48.0)?;
        assert!(o_bmp.width > 10 && o_bmp.height > 10);
        let center_o = o_bmp.coverage[(o_bmp.height / 2) * o_bmp.width + (o_bmp.width / 2)];
        assert_eq!(center_o, 0);
        assert!(o_bmp.coverage.contains(&255));
        assert!(o_bmp.coverage.iter().any(|&a| a > 0 && a < 255));

        let space_bmp = raster.rasterize_cached(shaped.glyphs[4].id, 48.0)?;
        assert_eq!((space_bmp.width, space_bmp.height), (0, 0));
        assert!(space_bmp.coverage.is_empty());

        let zero_bmp = raster.rasterize_cached(shaped.glyphs[0].id, 0.0)?;
        assert_eq!((zero_bmp.width, zero_bmp.height), (0, 0));

        for invalid in [-1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(
                raster
                    .rasterize_cached(shaped.glyphs[0].id, invalid)
                    .is_err()
            );
        }
        assert!(matches!(
            raster.rasterize_cached(shaped.glyphs[0].id, f32::MAX),
            Err(DocsightError::ResourceLimit { .. })
        ));

        let first = face.rasterize(shaped.glyphs[3].id, 36.0)?;
        let second = face.rasterize(shaped.glyphs[3].id, 36.0)?;
        assert_eq!(first.width, second.width);
        assert_eq!(first.height, second.height);
        assert_eq!(first.left, second.left);
        assert_eq!(first.bottom, second.bottom);
        assert_eq!(first.coverage, second.coverage);

        let o_pixels = (o_bmp.width * o_bmp.height) as u64;
        let exact_pixels = docsight_core::ResourceBudget {
            max_raster_pixels: Some(o_pixels),
            ..docsight_core::ResourceBudget::default()
        };
        let exact_book = FontBook::normalized_with_budget(&exact_pixels)?;
        let exact_face = exact_book.resolve(DEFAULT_FAMILY, false, false)?;
        assert_eq!(
            exact_face
                .rasterize(shaped.glyphs[0].id, 48.0)?
                .coverage
                .as_slice(),
            o_bmp.coverage.as_ref()
        );

        let tight_pixels = docsight_core::ResourceBudget {
            max_raster_pixels: Some(o_pixels - 1),
            ..docsight_core::ResourceBudget::default()
        };
        let limited_book = FontBook::normalized_with_budget(&tight_pixels)?;
        let limited_face = limited_book.resolve(DEFAULT_FAMILY, false, false)?;
        assert!(matches!(
            limited_face.rasterize(shaped.glyphs[0].id, 48.0),
            Err(DocsightError::ResourceLimit { resource, limit })
                if resource == "glyph raster pixels" && limit == o_pixels - 1
        ));

        let o_required_bytes = o_pixels
            + ((o_bmp.width + 1) * o_bmp.height.min(RASTER_BAND_ROWS) * std::mem::size_of::<f64>())
                as u64;
        let exact_mem = docsight_core::ResourceBudget {
            max_memory_bytes: Some(o_required_bytes),
            ..docsight_core::ResourceBudget::default()
        };
        let exact_mem_book = FontBook::normalized_with_budget(&exact_mem)?;
        let exact_mem_face = exact_mem_book.resolve(DEFAULT_FAMILY, false, false)?;
        assert_eq!(
            exact_mem_face
                .rasterize(shaped.glyphs[0].id, 48.0)?
                .coverage
                .as_slice(),
            o_bmp.coverage.as_ref()
        );

        let tight_mem = docsight_core::ResourceBudget {
            max_memory_bytes: Some(o_required_bytes - 1),
            ..docsight_core::ResourceBudget::default()
        };
        let limited_mem_book = FontBook::normalized_with_budget(&tight_mem)?;
        let limited_mem_face = limited_mem_book.resolve(DEFAULT_FAMILY, false, false)?;
        assert!(matches!(
            limited_mem_face.rasterize(shaped.glyphs[0].id, 48.0),
            Err(DocsightError::ResourceLimit { resource, limit })
                if resource == "glyph raster bytes" && limit == o_required_bytes - 1
        ));
        Ok(())
    }
}
