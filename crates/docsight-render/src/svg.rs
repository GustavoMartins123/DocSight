use crate::overlay::{DebugBox, RenderOverlayOptions, collect_page_debug_boxes};
use crate::{
    PreparedDocument, PreparedDocx, PreparedInner, PreparedPdf, RenderMetadata, RenderRequest,
    ensure_page_images_decoded, resolve_docx_target, resolve_pdf_target,
};
use docsight_core::{
    DecodedImage, Diagnostic, DiagnosticSeverity, DocsightError, PngStreamWriter, Rect,
};
use docsight_layout::{ShapeGeometryKind, ShapeLayout};
use docsight_pdf::{
    PdfTraceClip, PdfTraceDisplayOperation, PdfTraceFillRule, PdfTraceLineCap, PdfTraceLineJoin,
    PdfTracePathSegment,
};
use std::io::{self, Write};
use std::sync::Arc;

const BASE64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

struct Base64Writer<W: Write> {
    inner: W,
    pending: [u8; 3],
    pending_len: usize,
}

impl<W: Write> Base64Writer<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            pending: [0; 3],
            pending_len: 0,
        }
    }

    fn write_triplet(&mut self, bytes: [u8; 3]) -> io::Result<()> {
        let value = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
        let encoded = [
            BASE64_TABLE[((value >> 18) & 0x3F) as usize],
            BASE64_TABLE[((value >> 12) & 0x3F) as usize],
            BASE64_TABLE[((value >> 6) & 0x3F) as usize],
            BASE64_TABLE[(value & 0x3F) as usize],
        ];
        self.inner.write_all(&encoded)
    }

    fn finish(mut self) -> io::Result<W> {
        if self.pending_len == 1 {
            let value = u32::from(self.pending[0]) << 16;
            let encoded = [
                BASE64_TABLE[((value >> 18) & 0x3F) as usize],
                BASE64_TABLE[((value >> 12) & 0x3F) as usize],
                b'=',
                b'=',
            ];
            self.inner.write_all(&encoded)?;
        } else if self.pending_len == 2 {
            let value = (u32::from(self.pending[0]) << 16) | (u32::from(self.pending[1]) << 8);
            let encoded = [
                BASE64_TABLE[((value >> 18) & 0x3F) as usize],
                BASE64_TABLE[((value >> 12) & 0x3F) as usize],
                BASE64_TABLE[((value >> 6) & 0x3F) as usize],
                b'=',
            ];
            self.inner.write_all(&encoded)?;
        }
        Ok(self.inner)
    }
}

impl<W: Write> Write for Base64Writer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut rest = buf;
        if self.pending_len > 0 {
            let need = 3 - self.pending_len;
            let take = rest.len().min(need);
            self.pending[self.pending_len..self.pending_len + take].copy_from_slice(&rest[..take]);
            self.pending_len += take;
            rest = &rest[take..];
            if self.pending_len == 3 {
                let triplet = self.pending;
                self.pending_len = 0;
                self.write_triplet(triplet)?;
            }
        }
        let mut chunks = rest.chunks_exact(3);
        for chunk in chunks.by_ref() {
            self.write_triplet([chunk[0], chunk[1], chunk[2]])?;
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.pending[..rem.len()].copy_from_slice(rem);
            self.pending_len = rem.len();
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn svg_io_error(error: io::Error) -> DocsightError {
    DocsightError::BackendFailure {
        backend: "docsight-render-svg".to_owned(),
        message: format!("failed to write SVG stream: {error}"),
    }
}

fn write_fmt_pt<W: Write>(writer: &mut W, value: f32) -> io::Result<()> {
    if !value.is_finite() || value == 0.0 {
        return writer.write_all(b"0");
    }
    let formatted = format!("{value:.3}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" || trimmed.is_empty() {
        writer.write_all(b"0")
    } else {
        writer.write_all(trimmed.as_bytes())
    }
}

fn write_xml_escaped<W: Write>(
    writer: &mut W,
    text: &str,
    replaced_control: &mut bool,
) -> io::Result<()> {
    for ch in text.chars() {
        match ch {
            '&' => writer.write_all(b"&amp;")?,
            '<' => writer.write_all(b"&lt;")?,
            '>' => writer.write_all(b"&gt;")?,
            '"' => writer.write_all(b"&quot;")?,
            '\'' => writer.write_all(b"&apos;")?,
            '\t' | '\n' | '\r' => {
                let mut buf = [0_u8; 4];
                writer.write_all(ch.encode_utf8(&mut buf).as_bytes())?;
            }
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => {
                *replaced_control = true;
                writer.write_all("\u{FFFD}".as_bytes())?;
            }
            c => {
                let mut buf = [0_u8; 4];
                writer.write_all(c.encode_utf8(&mut buf).as_bytes())?;
            }
        }
    }
    Ok(())
}

fn write_hex_color<W: Write>(writer: &mut W, argb: u32) -> io::Result<()> {
    let r = (argb >> 16) & 0xFF;
    let g = (argb >> 8) & 0xFF;
    let b = argb & 0xFF;
    write!(writer, "#{r:02x}{g:02x}{b:02x}")
}

fn write_opacity_attr<W: Write>(writer: &mut W, attr_name: &str, argb: u32) -> io::Result<()> {
    let alpha = (argb >> 24) & 0xFF;
    if alpha < 255 {
        let opacity = alpha as f32 / 255.0;
        write!(writer, " {attr_name}=\"")?;
        write_fmt_pt(writer, opacity)?;
        writer.write_all(b"\"")?;
    }
    Ok(())
}

fn write_svg_header<W: Write>(writer: &mut W, target: Rect) -> io::Result<()> {
    writer.write_all(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n")?;
    writer.write_all(b"<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" version=\"1.1\" width=\"")?;
    write_fmt_pt(writer, target.width())?;
    writer.write_all(b"\" height=\"")?;
    write_fmt_pt(writer, target.height())?;
    writer.write_all(b"\" viewBox=\"")?;
    write_fmt_pt(writer, target.x0)?;
    writer.write_all(b" ")?;
    write_fmt_pt(writer, target.y0)?;
    writer.write_all(b" ")?;
    write_fmt_pt(writer, target.width())?;
    writer.write_all(b" ")?;
    write_fmt_pt(writer, target.height())?;
    writer.write_all(b"\">\n")?;
    writer.write_all(b"<rect x=\"")?;
    write_fmt_pt(writer, target.x0)?;
    writer.write_all(b"\" y=\"")?;
    write_fmt_pt(writer, target.y0)?;
    writer.write_all(b"\" width=\"")?;
    write_fmt_pt(writer, target.width())?;
    writer.write_all(b"\" height=\"")?;
    write_fmt_pt(writer, target.height())?;
    writer.write_all(b"\" fill=\"#ffffff\"/>\n")
}

fn write_shape_element<W: Write>(writer: &mut W, shape: &ShapeLayout) -> io::Result<()> {
    let has_fill = shape.fill_argb.is_some() && shape.kind != ShapeGeometryKind::Line;
    let has_stroke = shape.stroke_argb.is_some() && shape.stroke_width_pt > 0.0;
    if !has_fill && !has_stroke {
        return Ok(());
    }
    match shape.kind {
        ShapeGeometryKind::Line => {
            let Some(stroke) = shape.stroke_argb else {
                return Ok(());
            };
            let (x0, y0, x1, y1) = shape.line_points.unwrap_or((
                shape.rect.x0,
                shape.rect.y0,
                shape.rect.x1,
                shape.rect.y1,
            ));
            writer.write_all(b"<line x1=\"")?;
            write_fmt_pt(writer, x0)?;
            writer.write_all(b"\" y1=\"")?;
            write_fmt_pt(writer, y0)?;
            writer.write_all(b"\" x2=\"")?;
            write_fmt_pt(writer, x1)?;
            writer.write_all(b"\" y2=\"")?;
            write_fmt_pt(writer, y1)?;
            writer.write_all(b"\" stroke=\"")?;
            write_hex_color(writer, stroke)?;
            writer.write_all(b"\"")?;
            write_opacity_attr(writer, "stroke-opacity", stroke)?;
            writer.write_all(b" stroke-width=\"")?;
            write_fmt_pt(writer, shape.stroke_width_pt)?;
            writer.write_all(b"\"/>\n")
        }
        ShapeGeometryKind::Rect | ShapeGeometryKind::RoundRect => {
            writer.write_all(b"<rect x=\"")?;
            write_fmt_pt(writer, shape.rect.x0)?;
            writer.write_all(b"\" y=\"")?;
            write_fmt_pt(writer, shape.rect.y0)?;
            writer.write_all(b"\" width=\"")?;
            write_fmt_pt(writer, shape.rect.width())?;
            writer.write_all(b"\" height=\"")?;
            write_fmt_pt(writer, shape.rect.height())?;
            writer.write_all(b"\"")?;
            if shape.kind == ShapeGeometryKind::RoundRect && shape.corner_radius_pt > 0.0 {
                let r = shape
                    .corner_radius_pt
                    .min(shape.rect.width() * 0.5)
                    .min(shape.rect.height() * 0.5);
                writer.write_all(b" rx=\"")?;
                write_fmt_pt(writer, r)?;
                writer.write_all(b"\" ry=\"")?;
                write_fmt_pt(writer, r)?;
                writer.write_all(b"\"")?;
            }
            write_shape_paint_attrs(writer, shape)?;
            writer.write_all(b"/>\n")
        }
        ShapeGeometryKind::Ellipse => {
            let rx = shape.rect.width() * 0.5;
            let ry = shape.rect.height() * 0.5;
            let cx = shape.rect.x0 + rx;
            let cy = shape.rect.y0 + ry;
            writer.write_all(b"<ellipse cx=\"")?;
            write_fmt_pt(writer, cx)?;
            writer.write_all(b"\" cy=\"")?;
            write_fmt_pt(writer, cy)?;
            writer.write_all(b"\" rx=\"")?;
            write_fmt_pt(writer, rx)?;
            writer.write_all(b"\" ry=\"")?;
            write_fmt_pt(writer, ry)?;
            writer.write_all(b"\"")?;
            write_shape_paint_attrs(writer, shape)?;
            writer.write_all(b"/>\n")
        }
    }
}

fn write_shape_paint_attrs<W: Write>(writer: &mut W, shape: &ShapeLayout) -> io::Result<()> {
    if let Some(fill) = shape.fill_argb {
        writer.write_all(b" fill=\"")?;
        write_hex_color(writer, fill)?;
        writer.write_all(b"\"")?;
        write_opacity_attr(writer, "fill-opacity", fill)?;
    } else {
        writer.write_all(b" fill=\"none\"")?;
    }
    if let Some(stroke) = shape.stroke_argb
        && shape.stroke_width_pt > 0.0
    {
        writer.write_all(b" stroke=\"")?;
        write_hex_color(writer, stroke)?;
        writer.write_all(b"\"")?;
        write_opacity_attr(writer, "stroke-opacity", stroke)?;
        writer.write_all(b" stroke-width=\"")?;
        write_fmt_pt(writer, shape.stroke_width_pt)?;
        writer.write_all(b"\"")?;
    }
    Ok(())
}

fn write_rect_element<W: Write>(writer: &mut W, rect: Rect, argb: u32) -> io::Result<()> {
    let width = rect.width();
    let height = rect.height();
    if width <= 0.0 || height <= 0.0 {
        return Ok(());
    }
    writer.write_all(b"<rect x=\"")?;
    write_fmt_pt(writer, rect.x0)?;
    writer.write_all(b"\" y=\"")?;
    write_fmt_pt(writer, rect.y0)?;
    writer.write_all(b"\" width=\"")?;
    write_fmt_pt(writer, width)?;
    writer.write_all(b"\" height=\"")?;
    write_fmt_pt(writer, height)?;
    writer.write_all(b"\" fill=\"")?;
    write_hex_color(writer, argb)?;
    writer.write_all(b"\"")?;
    write_opacity_attr(writer, "fill-opacity", argb)?;
    writer.write_all(b"/>\n")
}

fn write_embedded_image<W: Write>(
    writer: &mut W,
    rect: Rect,
    image: &DecodedImage,
) -> Result<(), DocsightError> {
    let width = rect.width();
    let height = rect.height();
    if width <= 0.0 || height <= 0.0 {
        return Ok(());
    }
    let row_bytes = usize::try_from(image.width)
        .ok()
        .and_then(|w| w.checked_mul(4))
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "image row bytes".to_owned(),
            limit: usize::MAX as u64,
        })?;
    let expected_bytes = row_bytes
        .checked_mul(image.height as usize)
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "image buffer bytes".to_owned(),
            limit: usize::MAX as u64,
        })?;
    if image.rgba.len() != expected_bytes {
        return Err(DocsightError::BackendFailure {
            backend: "docsight-render-svg".to_owned(),
            message: "decoded image pixel buffer disagrees with its dimensions".to_owned(),
        });
    }
    writer.write_all(b"<image x=\"").map_err(svg_io_error)?;
    write_fmt_pt(writer, rect.x0).map_err(svg_io_error)?;
    writer.write_all(b"\" y=\"").map_err(svg_io_error)?;
    write_fmt_pt(writer, rect.y0).map_err(svg_io_error)?;
    writer.write_all(b"\" width=\"").map_err(svg_io_error)?;
    write_fmt_pt(writer, width).map_err(svg_io_error)?;
    writer.write_all(b"\" height=\"").map_err(svg_io_error)?;
    write_fmt_pt(writer, height).map_err(svg_io_error)?;
    writer
        .write_all(b"\" preserveAspectRatio=\"none\" xlink:href=\"data:image/png;base64,")
        .map_err(svg_io_error)?;
    let b64 = Base64Writer::new(&mut *writer);
    let mut png = PngStreamWriter::new_rgba(b64, image.width, image.height)?;
    for row in image.rgba.chunks_exact(row_bytes) {
        png.write_row(row)?;
    }
    let b64 = png.finish()?;
    b64.finish().map_err(svg_io_error)?;
    writer.write_all(b"\"/>\n").map_err(svg_io_error)
}

fn write_path_d<W: Write>(writer: &mut W, segments: &[PdfTracePathSegment]) -> io::Result<()> {
    for (index, segment) in segments.iter().enumerate() {
        if index > 0 {
            writer.write_all(b" ")?;
        }
        match segment {
            PdfTracePathSegment::Move { point } => {
                writer.write_all(b"M")?;
                write_fmt_pt(writer, point.x)?;
                writer.write_all(b",")?;
                write_fmt_pt(writer, point.y)?;
            }
            PdfTracePathSegment::Line { point } => {
                writer.write_all(b"L")?;
                write_fmt_pt(writer, point.x)?;
                writer.write_all(b",")?;
                write_fmt_pt(writer, point.y)?;
            }
            PdfTracePathSegment::Cubic {
                control_1,
                control_2,
                end,
            } => {
                writer.write_all(b"C")?;
                write_fmt_pt(writer, control_1.x)?;
                writer.write_all(b",")?;
                write_fmt_pt(writer, control_1.y)?;
                writer.write_all(b" ")?;
                write_fmt_pt(writer, control_2.x)?;
                writer.write_all(b",")?;
                write_fmt_pt(writer, control_2.y)?;
                writer.write_all(b" ")?;
                write_fmt_pt(writer, end.x)?;
                writer.write_all(b",")?;
                write_fmt_pt(writer, end.y)?;
            }
            PdfTracePathSegment::Close => writer.write_all(b"Z")?,
        }
    }
    Ok(())
}

fn write_clip_defs<W: Write>(
    writer: &mut W,
    operations: &[PdfTraceDisplayOperation],
) -> io::Result<Vec<Option<usize>>> {
    let mut op_clips = Vec::with_capacity(operations.len());
    let mut clip_id = 0_usize;
    let mut wrote_defs = false;
    for operation in operations {
        let clips = match operation {
            PdfTraceDisplayOperation::Text { clips, .. }
            | PdfTraceDisplayOperation::Fill { clips, .. }
            | PdfTraceDisplayOperation::Stroke { clips, .. }
            | PdfTraceDisplayOperation::Figure { clips, .. } => clips,
        };
        if clips.is_empty() {
            op_clips.push(None);
            continue;
        }
        if !wrote_defs {
            writer.write_all(b"<defs>\n")?;
            wrote_defs = true;
        }
        let mut parent_id: Option<usize> = None;
        for clip in clips {
            clip_id += 1;
            write_clip_path_def(writer, clip_id, parent_id, clip)?;
            parent_id = Some(clip_id);
        }
        op_clips.push(parent_id);
    }
    if wrote_defs {
        writer.write_all(b"</defs>\n")?;
    }
    Ok(op_clips)
}

fn write_clip_path_def<W: Write>(
    writer: &mut W,
    id: usize,
    parent_id: Option<usize>,
    clip: &PdfTraceClip,
) -> io::Result<()> {
    write!(writer, "<clipPath id=\"c{id}\"")?;
    if let Some(parent) = parent_id {
        write!(writer, " clip-path=\"url(#c{parent})\"")?;
    }
    writer.write_all(b"><path d=\"")?;
    for (poly_index, polygon) in clip.polygons.iter().enumerate() {
        if polygon.is_empty() {
            continue;
        }
        if poly_index > 0 {
            writer.write_all(b" ")?;
        }
        for (index, point) in polygon.iter().enumerate() {
            if index == 0 {
                writer.write_all(b"M")?;
            } else {
                writer.write_all(b" L")?;
            }
            write_fmt_pt(writer, point.x)?;
            writer.write_all(b",")?;
            write_fmt_pt(writer, point.y)?;
        }
        writer.write_all(b"Z")?;
    }
    writer.write_all(b"\"")?;
    if clip.fill_rule == PdfTraceFillRule::EvenOdd {
        writer.write_all(b" clip-rule=\"evenodd\"")?;
    }
    writer.write_all(b"/></clipPath>\n")
}

fn write_debug_overlay_group<W: Write>(
    writer: &mut W,
    boxes: &[DebugBox],
    labels: bool,
    replaced_control: &mut bool,
) -> io::Result<()> {
    if boxes.is_empty() {
        return Ok(());
    }
    writer.write_all(b"<g id=\"docsight-debug-boxes\">\n")?;
    for debug_box in boxes {
        let color = debug_box.color_hex();
        writer.write_all(b"<rect x=\"")?;
        write_fmt_pt(writer, debug_box.rect.x0)?;
        writer.write_all(b"\" y=\"")?;
        write_fmt_pt(writer, debug_box.rect.y0)?;
        writer.write_all(b"\" width=\"")?;
        write_fmt_pt(writer, debug_box.rect.width())?;
        writer.write_all(b"\" height=\"")?;
        write_fmt_pt(writer, debug_box.rect.height())?;
        write!(
            writer,
            "\" fill=\"none\" stroke=\"{color}\" stroke-width=\"0.75\" data-object-id=\""
        )?;
        write_xml_escaped(writer, &debug_box.id, replaced_control)?;
        writeln!(writer, "\" data-kind=\"{}\"/>", debug_box.kind_label)?;
    }
    if labels {
        for debug_box in boxes {
            if !debug_box.draw_label || debug_box.id.is_empty() {
                continue;
            }
            let bg = debug_box.color_hex();
            let fg_rgb = debug_box.text_color_rgb();
            let fg = format!("#{:02x}{:02x}{:02x}", fg_rgb[0], fg_rgb[1], fg_rgb[2]);
            let char_count = debug_box.id.chars().count();
            let label_w = (char_count as f32) * 3.6 + 4.0;
            let label_h = 8.0_f32;
            writer.write_all(b"<rect x=\"")?;
            write_fmt_pt(writer, debug_box.rect.x0)?;
            writer.write_all(b"\" y=\"")?;
            write_fmt_pt(writer, debug_box.rect.y0)?;
            writer.write_all(b"\" width=\"")?;
            write_fmt_pt(writer, label_w)?;
            writer.write_all(b"\" height=\"")?;
            write_fmt_pt(writer, label_h)?;
            writeln!(writer, "\" fill=\"{bg}\"/>")?;
            writer.write_all(b"<text x=\"")?;
            write_fmt_pt(writer, debug_box.rect.x0 + 2.0)?;
            writer.write_all(b"\" y=\"")?;
            write_fmt_pt(writer, debug_box.rect.y0 + 6.0)?;
            write!(
                writer,
                "\" font-family=\"monospace\" font-size=\"6\" fill=\"{fg}\">"
            )?;
            write_xml_escaped(writer, &debug_box.id, replaced_control)?;
            writer.write_all(b"</text>\n")?;
        }
    }
    writer.write_all(b"</g>\n")
}

fn control_char_warning(page: u32) -> Diagnostic {
    Diagnostic {
        code: "RENDER_SVG_CONTROL_CHAR_REPLACED".to_owned(),
        severity: DiagnosticSeverity::Warning,
        message: format!(
            "one or more invalid XML 1.0 control characters on page {page} were replaced with U+FFFD"
        ),
        effect: "SVG text preserves well-formed XML 1.0 while marking unsupported control bytes"
            .to_owned(),
        object: None,
        page: Some(page),
        occurrences: None,
    }
}

fn checked_svg_dims(target: Rect, dpi: u16) -> Result<(u32, u32), DocsightError> {
    if dpi < 36 {
        return Err(DocsightError::InvalidArgument {
            message: "DPI must be at least 36".to_owned(),
        });
    }
    let scale = f32::from(dpi) / 72.0;
    let width = (target.width() * scale).ceil();
    let height = (target.height() * scale).ceil();
    if !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
        || width > u32::MAX as f32
        || height > u32::MAX as f32
    {
        return Err(DocsightError::InvalidArgument {
            message: "SVG target dimensions are outside the supported range".to_owned(),
        });
    }
    Ok((width as u32, height as u32))
}

pub fn render_prepared_svg_to_writer<W: Write>(
    prepared: &PreparedDocument<'_>,
    request: &RenderRequest,
    overlay: RenderOverlayOptions,
    mut writer: W,
) -> Result<(RenderMetadata, Vec<Diagnostic>, W), DocsightError> {
    overlay.validate()?;
    match &prepared.inner {
        PreparedInner::Docx(docx) => render_docx_svg(prepared, docx, request, overlay, &mut writer)
            .map(|(meta, warnings)| (meta, warnings, writer)),
        PreparedInner::Pdf(pdf) => render_pdf_svg(prepared, pdf, request, overlay, &mut writer)
            .map(|(meta, warnings)| (meta, warnings, writer)),
    }
}

fn render_docx_svg<W: Write>(
    prepared: &PreparedDocument<'_>,
    docx: &PreparedDocx,
    request: &RenderRequest,
    overlay: RenderOverlayOptions,
    writer: &mut W,
) -> Result<(RenderMetadata, Vec<Diagnostic>), DocsightError> {
    let (page, crop_box, mut warnings) = resolve_docx_target(docx, request)?;
    let page_rect = Rect::new(0.0, 0.0, page.width_pt, page.height_pt)?;
    let target = match crop_box {
        Some(rect) => rect,
        None => page_rect,
    };
    let (width_px, height_px) = checked_svg_dims(target, request.dpi)?;
    let bypassed = {
        let mut archive = docx.archive.borrow_mut();
        let mut cache = docx.image_cache.borrow_mut();
        ensure_page_images_decoded(
            prepared.source,
            &mut archive,
            page,
            &mut cache,
            &prepared.budget,
        )?
    };
    let images = docx.image_cache.borrow();
    let mut replaced_control = false;
    write_svg_header(writer, target).map_err(svg_io_error)?;
    for fill in &page.fills {
        write_rect_element(writer, fill.rect, fill.color_argb).map_err(svg_io_error)?;
    }
    for image in &page.images {
        let decoded = images
            .peek(&image.target)
            .or_else(|| bypassed.get(&image.target))
            .ok_or_else(|| DocsightError::BackendFailure {
                backend: "docsight-render-svg".to_owned(),
                message: format!(
                    "validated image {} has no decoded pixel buffer",
                    image.target
                ),
            })?;
        write_embedded_image(writer, image.rect, decoded)?;
    }
    for border in &page.borders {
        write_rect_element(writer, border.rect, border.color_argb).map_err(svg_io_error)?;
    }
    for shape in &page.shapes {
        write_shape_element(writer, shape).map_err(svg_io_error)?;
    }
    for run in &page.runs {
        if let Some(highlight) = run.highlight_argb {
            write_rect_element(writer, run.bbox, highlight).map_err(svg_io_error)?;
        }
        if !run.text.is_empty() {
            writer.write_all(b"<text x=\"").map_err(svg_io_error)?;
            write_fmt_pt(writer, run.bbox.x0).map_err(svg_io_error)?;
            writer.write_all(b"\" y=\"").map_err(svg_io_error)?;
            write_fmt_pt(writer, run.baseline).map_err(svg_io_error)?;
            writer
                .write_all(b"\" font-family=\"")
                .map_err(svg_io_error)?;
            write_xml_escaped(writer, &run.font_family, &mut replaced_control)
                .map_err(svg_io_error)?;
            writer.write_all(b"\" font-size=\"").map_err(svg_io_error)?;
            write_fmt_pt(writer, run.font_size).map_err(svg_io_error)?;
            writer.write_all(b"\"").map_err(svg_io_error)?;
            if run.bold {
                writer
                    .write_all(b" font-weight=\"bold\"")
                    .map_err(svg_io_error)?;
            }
            if run.italic {
                writer
                    .write_all(b" font-style=\"italic\"")
                    .map_err(svg_io_error)?;
            }
            if run.rtl {
                writer
                    .write_all(b" direction=\"rtl\"")
                    .map_err(svg_io_error)?;
            }
            writer.write_all(b" fill=\"").map_err(svg_io_error)?;
            write_hex_color(writer, run.color_argb).map_err(svg_io_error)?;
            writer.write_all(b"\"").map_err(svg_io_error)?;
            write_opacity_attr(writer, "fill-opacity", run.color_argb).map_err(svg_io_error)?;
            writer
                .write_all(b" xml:space=\"preserve\">")
                .map_err(svg_io_error)?;
            write_xml_escaped(writer, &run.text, &mut replaced_control).map_err(svg_io_error)?;
            writer.write_all(b"</text>\n").map_err(svg_io_error)?;
        }
        if let Some(underline) = run.underline {
            write_rect_element(writer, underline, run.color_argb).map_err(svg_io_error)?;
        }
        if let Some(strike) = run.strike {
            write_rect_element(writer, strike, run.color_argb).map_err(svg_io_error)?;
        }
    }
    if overlay.debug_boxes {
        let boxes = collect_page_debug_boxes(&docx.laid_out.document, page.number);
        write_debug_overlay_group(writer, &boxes, overlay.labels, &mut replaced_control)
            .map_err(svg_io_error)?;
    }
    writer.write_all(b"</svg>\n").map_err(svg_io_error)?;
    if replaced_control {
        warnings.push(control_char_warning(page.number));
    }
    Ok((
        RenderMetadata {
            page: page.number,
            dpi: request.dpi,
            bbox: target,
            width_px,
            height_px,
            media_type: "image/svg+xml",
        },
        warnings,
    ))
}

fn render_pdf_svg<W: Write>(
    prepared: &PreparedDocument<'_>,
    pdf: &PreparedPdf,
    request: &RenderRequest,
    overlay: RenderOverlayOptions,
    writer: &mut W,
) -> Result<(RenderMetadata, Vec<Diagnostic>), DocsightError> {
    let (page_num, bbox, extra_warning) = resolve_pdf_target(prepared, pdf, request)?;
    let data = pdf.pdf.svg_page_data(page_num)?;
    let page_rect = Rect::new(0.0, 0.0, data.trace.width_pt, data.trace.height_pt)?;
    let target = match bbox {
        Some(rect) => {
            if rect.x0 < page_rect.x0
                || rect.y0 < page_rect.y0
                || rect.x1 > page_rect.x1
                || rect.y1 > page_rect.y1
            {
                return Err(DocsightError::InvalidArgument {
                    message: "crop rectangle must be fully inside the PDF page".to_owned(),
                });
            }
            rect
        }
        None => page_rect,
    };
    let (width_px, height_px) = checked_svg_dims(target, request.dpi)?;
    let mut warnings = data.trace.warnings;
    warnings.extend(extra_warning);
    let mut replaced_control = false;
    write_svg_header(writer, target).map_err(svg_io_error)?;
    let op_clips = write_clip_defs(writer, &data.trace.operations).map_err(svg_io_error)?;
    let mut figure_iter = data.figure_images.iter();
    for (op_index, (operation, clip_id)) in data.trace.operations.iter().zip(op_clips).enumerate() {
        let invisible_type3_text = data.type3_text_op_indices.binary_search(&op_index).is_ok();
        if let Some(id) = clip_id {
            writeln!(writer, "<g clip-path=\"url(#c{id})\">").map_err(svg_io_error)?;
        }
        write_pdf_operation(
            writer,
            operation,
            invisible_type3_text,
            &mut figure_iter,
            &mut replaced_control,
        )?;
        if clip_id.is_some() {
            writer.write_all(b"</g>\n").map_err(svg_io_error)?;
        }
    }
    if overlay.debug_boxes {
        let document = prepared.document()?;
        let boxes = collect_page_debug_boxes(document, page_num);
        write_debug_overlay_group(writer, &boxes, overlay.labels, &mut replaced_control)
            .map_err(svg_io_error)?;
    }
    writer.write_all(b"</svg>\n").map_err(svg_io_error)?;
    if replaced_control {
        warnings.push(control_char_warning(page_num));
    }
    Ok((
        RenderMetadata {
            page: page_num,
            dpi: request.dpi,
            bbox: target,
            width_px,
            height_px,
            media_type: "image/svg+xml",
        },
        warnings,
    ))
}

fn write_pdf_operation<'a, W: Write>(
    writer: &mut W,
    operation: &PdfTraceDisplayOperation,
    invisible_type3_text: bool,
    figure_iter: &mut impl Iterator<Item = &'a Option<Arc<DecodedImage>>>,
    replaced_control: &mut bool,
) -> Result<(), DocsightError> {
    match operation {
        PdfTraceDisplayOperation::Fill {
            path,
            color_argb,
            fill_rule,
            ..
        } => {
            writer.write_all(b"<path d=\"").map_err(svg_io_error)?;
            write_path_d(writer, path).map_err(svg_io_error)?;
            writer.write_all(b"\" fill=\"").map_err(svg_io_error)?;
            write_hex_color(writer, *color_argb).map_err(svg_io_error)?;
            writer.write_all(b"\"").map_err(svg_io_error)?;
            write_opacity_attr(writer, "fill-opacity", *color_argb).map_err(svg_io_error)?;
            if *fill_rule == PdfTraceFillRule::EvenOdd {
                writer
                    .write_all(b" fill-rule=\"evenodd\"")
                    .map_err(svg_io_error)?;
            }
            writer.write_all(b"/>\n").map_err(svg_io_error)
        }
        PdfTraceDisplayOperation::Stroke {
            path,
            color_argb,
            width_pt,
            line_cap,
            line_join,
            miter_limit,
            dash_pattern_pt,
            dash_phase_pt,
            ..
        } => {
            writer.write_all(b"<path d=\"").map_err(svg_io_error)?;
            write_path_d(writer, path).map_err(svg_io_error)?;
            writer
                .write_all(b"\" fill=\"none\" stroke=\"")
                .map_err(svg_io_error)?;
            write_hex_color(writer, *color_argb).map_err(svg_io_error)?;
            writer.write_all(b"\"").map_err(svg_io_error)?;
            write_opacity_attr(writer, "stroke-opacity", *color_argb).map_err(svg_io_error)?;
            writer
                .write_all(b" stroke-width=\"")
                .map_err(svg_io_error)?;
            write_fmt_pt(writer, *width_pt).map_err(svg_io_error)?;
            let cap = match line_cap {
                PdfTraceLineCap::Butt => "butt",
                PdfTraceLineCap::Round => "round",
                PdfTraceLineCap::Square => "square",
            };
            let join = match line_join {
                PdfTraceLineJoin::Miter => "miter",
                PdfTraceLineJoin::Round => "round",
                PdfTraceLineJoin::Bevel => "bevel",
            };
            write!(
                writer,
                "\" stroke-linecap=\"{cap}\" stroke-linejoin=\"{join}\" stroke-miterlimit=\""
            )
            .map_err(svg_io_error)?;
            write_fmt_pt(writer, *miter_limit).map_err(svg_io_error)?;
            writer.write_all(b"\"").map_err(svg_io_error)?;
            if !dash_pattern_pt.is_empty() {
                writer
                    .write_all(b" stroke-dasharray=\"")
                    .map_err(svg_io_error)?;
                for (idx, dash) in dash_pattern_pt.iter().enumerate() {
                    if idx > 0 {
                        writer.write_all(b" ").map_err(svg_io_error)?;
                    }
                    write_fmt_pt(writer, *dash).map_err(svg_io_error)?;
                }
                writer
                    .write_all(b"\" stroke-dashoffset=\"")
                    .map_err(svg_io_error)?;
                write_fmt_pt(writer, *dash_phase_pt).map_err(svg_io_error)?;
                writer.write_all(b"\"").map_err(svg_io_error)?;
            }
            writer.write_all(b"/>\n").map_err(svg_io_error)
        }
        PdfTraceDisplayOperation::Text {
            text,
            bbox,
            font_size_pt,
            font_name,
            bold,
            color_argb,
            stroke_color_argb,
            stroke_width_pt,
            render_mode,
            mirrored_x,
            ..
        } => {
            if text.is_empty() {
                return Ok(());
            }
            let baseline_y = (bbox.y1 - font_size_pt * 0.2).max(bbox.y0);
            writer.write_all(b"<text x=\"").map_err(svg_io_error)?;
            write_fmt_pt(writer, bbox.x0).map_err(svg_io_error)?;
            writer.write_all(b"\" y=\"").map_err(svg_io_error)?;
            write_fmt_pt(writer, baseline_y).map_err(svg_io_error)?;
            writer
                .write_all(b"\" font-family=\"")
                .map_err(svg_io_error)?;
            write_xml_escaped(writer, font_name, replaced_control).map_err(svg_io_error)?;
            writer.write_all(b"\" font-size=\"").map_err(svg_io_error)?;
            write_fmt_pt(writer, *font_size_pt).map_err(svg_io_error)?;
            writer.write_all(b"\"").map_err(svg_io_error)?;
            if *bold {
                writer
                    .write_all(b" font-weight=\"bold\"")
                    .map_err(svg_io_error)?;
            }
            match if invisible_type3_text {
                3
            } else {
                *render_mode
            } {
                1 => {
                    writer
                        .write_all(b" fill=\"none\" stroke=\"")
                        .map_err(svg_io_error)?;
                    write_hex_color(writer, *stroke_color_argb).map_err(svg_io_error)?;
                    writer
                        .write_all(b"\" stroke-width=\"")
                        .map_err(svg_io_error)?;
                    write_fmt_pt(writer, *stroke_width_pt).map_err(svg_io_error)?;
                    writer.write_all(b"\"").map_err(svg_io_error)?;
                }
                2 => {
                    writer.write_all(b" fill=\"").map_err(svg_io_error)?;
                    write_hex_color(writer, *color_argb).map_err(svg_io_error)?;
                    writer.write_all(b"\"").map_err(svg_io_error)?;
                    write_opacity_attr(writer, "fill-opacity", *color_argb)
                        .map_err(svg_io_error)?;
                    writer.write_all(b" stroke=\"").map_err(svg_io_error)?;
                    write_hex_color(writer, *stroke_color_argb).map_err(svg_io_error)?;
                    writer
                        .write_all(b"\" stroke-width=\"")
                        .map_err(svg_io_error)?;
                    write_fmt_pt(writer, *stroke_width_pt).map_err(svg_io_error)?;
                    writer.write_all(b"\"").map_err(svg_io_error)?;
                }
                3 => {
                    writer
                        .write_all(b" fill=\"#000000\" fill-opacity=\"0\"")
                        .map_err(svg_io_error)?;
                }
                _ => {
                    writer.write_all(b" fill=\"").map_err(svg_io_error)?;
                    write_hex_color(writer, *color_argb).map_err(svg_io_error)?;
                    writer.write_all(b"\"").map_err(svg_io_error)?;
                    write_opacity_attr(writer, "fill-opacity", *color_argb)
                        .map_err(svg_io_error)?;
                }
            }
            if *mirrored_x {
                let cx = bbox.x0 + bbox.width() * 0.5;
                writer
                    .write_all(b" transform=\"translate(")
                    .map_err(svg_io_error)?;
                write_fmt_pt(writer, cx).map_err(svg_io_error)?;
                writer
                    .write_all(b",0) scale(-1,1) translate(")
                    .map_err(svg_io_error)?;
                write_fmt_pt(writer, -cx).map_err(svg_io_error)?;
                writer.write_all(b",0)\"").map_err(svg_io_error)?;
            }
            writer
                .write_all(b" xml:space=\"preserve\">")
                .map_err(svg_io_error)?;
            write_xml_escaped(writer, text, replaced_control).map_err(svg_io_error)?;
            writer.write_all(b"</text>\n").map_err(svg_io_error)
        }
        PdfTraceDisplayOperation::Figure {
            bbox,
            resource_name,
            ..
        } => {
            let decoded = figure_iter
                .next()
                .and_then(|entry| entry.as_ref())
                .ok_or_else(|| DocsightError::BackendFailure {
                    backend: "docsight-render-svg".to_owned(),
                    message: format!(
                        "PDF image resource {resource_name} has no decoded pixel buffer for SVG embedding"
                    ),
                })?;
            write_embedded_image(writer, *bbox, decoded)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_base64_encodes_all_padding_cases() -> io::Result<()> {
        for (input, expected) in [
            (b"".as_slice(), ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foobar", "Zm9vYmFy"),
        ] {
            let mut out = Vec::new();
            let mut enc = Base64Writer::new(&mut out);
            enc.write_all(input)?;
            enc.finish()?;
            assert_eq!(std::str::from_utf8(&out).unwrap_or(""), expected);
        }
        Ok(())
    }

    #[test]
    fn xml_escaping_escapes_special_chars_and_flags_control_bytes() -> io::Result<()> {
        let mut out = Vec::new();
        let mut replaced = false;
        write_xml_escaped(&mut out, "<a&b \"c\" 'd'\x07>", &mut replaced)?;
        assert!(replaced);
        assert_eq!(
            std::str::from_utf8(&out).unwrap_or(""),
            "&lt;a&amp;b &quot;c&quot; &apos;d&apos;\u{FFFD}&gt;"
        );
        Ok(())
    }
}
