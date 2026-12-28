use docsight_core::{DocsightError, DocumentSource, OverlayKind, Rect};
use docsight_pdf::PdfDocument;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use std::io::Write;

fn build_pdf(objects: &[(String, Option<Vec<u8>>)]) -> Vec<u8> {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, (header, stream_data)) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        match stream_data {
            Some(data) => {
                pdf.extend_from_slice(
                    format!("{} 0 obj\n{header}\nstream\n", index + 1).as_bytes(),
                );
                pdf.extend_from_slice(data);
                pdf.extend_from_slice(b"\nendstream\nendobj\n");
            }
            None => {
                pdf.extend_from_slice(
                    format!("{} 0 obj\n{header}\nendobj\n", index + 1).as_bytes(),
                );
            }
        }
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

fn simple_page_pdf(
    media_box: &str,
    resources: &str,
    content: &[u8],
    extra_objects: &[(String, Option<Vec<u8>>)],
) -> Vec<u8> {
    let mut objects = vec![
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox {media_box} /Resources << {resources} >> /Contents 4 0 R >>"
            ),
            None,
        ),
        (
            format!("<< /Length {} >>", content.len()),
            Some(content.to_vec()),
        ),
    ];
    objects.extend_from_slice(extra_objects);
    build_pdf(&objects)
}

fn pixel_rgb(pixels: &[u8], width: u32, x: u32, y: u32) -> [u8; 3] {
    let idx = (y as usize * width as usize + x as usize) * 3;
    [pixels[idx], pixels[idx + 1], pixels[idx + 2]]
}

fn assert_rgb_near(actual: [u8; 3], expected: [u8; 3], tol: u8, label: &str) {
    for channel in 0..3 {
        let diff = actual[channel].abs_diff(expected[channel]);
        assert!(
            diff <= tol,
            "{label}: channel {channel} actual={actual:?} expected={expected:?} tol={tol}"
        );
    }
}

fn zlib_compress(data: &[u8]) -> Result<Vec<u8>, DocsightError> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(data)
        .map_err(|e| DocsightError::MalformedDocument {
            message: e.to_string(),
        })?;
    encoder
        .finish()
        .map_err(|e| DocsightError::MalformedDocument {
            message: e.to_string(),
        })
}

#[test]
fn blend_modes_multiply_screen_overlay_and_compatible() -> Result<(), DocsightError> {
    let cases = [
        ("Multiply", [51, 77, 26]),
        ("Screen", [217, 217, 153]),
        ("Overlay", [179, 153, 51]),
        ("Compatible", [64, 191, 128]),
    ];
    for (mode, expected) in cases {
        let content = b"0.8 0.4 0.2 rg 0 0 40 40 re f /GS0 gs 0.25 0.75 0.5 rg 0 0 40 40 re f";
        let extra = [(format!("<< /Type /ExtGState /BM /{mode} >>"), None)];
        let pdf = simple_page_pdf(
            "[0 0 40 40]",
            "/ExtGState << /GS0 5 0 R >>",
            content,
            &extra,
        );
        let doc = PdfDocument::open(&DocumentSource::from_bytes(pdf)?)?;
        let raster = doc.rasterize(1, 72, None)?;
        assert!(
            !raster
                .warnings
                .iter()
                .any(|w| w.code == "PDF_BLEND_MODE_UNSUPPORTED"),
            "unexpected warning for {mode}: {:?}",
            raster.warnings
        );
        assert_rgb_near(
            pixel_rgb(&raster.pixels, raster.width_px, 20, 20),
            expected,
            3,
            mode,
        );
    }
    Ok(())
}

#[test]
fn blend_mode_array_picks_first_supported_or_warns() -> Result<(), DocsightError> {
    let content = b"0.8 0.4 0.2 rg 0 0 40 40 re f /GS0 gs 0.25 0.75 0.5 rg 0 0 40 40 re f";
    let supported_extra = [(
        "<< /Type /ExtGState /BM [/ColorDodge /Multiply] >>".to_owned(),
        None,
    )];
    let supported_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/ExtGState << /GS0 5 0 R >>",
        content,
        &supported_extra,
    );
    let supported_raster =
        PdfDocument::open(&DocumentSource::from_bytes(supported_pdf)?)?.rasterize(1, 72, None)?;
    assert!(
        !supported_raster
            .warnings
            .iter()
            .any(|w| w.code == "PDF_BLEND_MODE_UNSUPPORTED")
    );
    assert_rgb_near(
        pixel_rgb(&supported_raster.pixels, supported_raster.width_px, 20, 20),
        [51, 77, 26],
        3,
        "BM array fallback to Multiply",
    );

    let unsupported_extra = [(
        "<< /Type /ExtGState /BM [/ColorDodge /Darken] >>".to_owned(),
        None,
    )];
    let unsupported_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/ExtGState << /GS0 5 0 R >>",
        content,
        &unsupported_extra,
    );
    let unsupported_raster =
        PdfDocument::open(&DocumentSource::from_bytes(unsupported_pdf)?)?.rasterize(1, 72, None)?;
    assert!(
        unsupported_raster
            .warnings
            .iter()
            .any(|w| w.code == "PDF_BLEND_MODE_UNSUPPORTED")
    );
    Ok(())
}

#[test]
fn soft_mask_alpha_and_none_clear() -> Result<(), DocsightError> {
    let mask_stream = b"/GSA gs 0 0 0 rg 0 0 20 40 re f";
    let content = b"/GS_MASK gs 1 0 0 rg 0 0 40 40 re f /GS_CLEAR gs 0 0 1 rg 25 10 10 20 re f";
    let extra = [
        (
            "<< /Type /ExtGState /SMask << /Type /Mask /S /Alpha /G 6 0 R >> >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 40 40] /Group << /S /Transparency /CS /DeviceRGB >> /Resources << /ExtGState << /GSA 7 0 R >> >> /Length {} >>",
                mask_stream.len()
            ),
            Some(mask_stream.to_vec()),
        ),
        ("<< /Type /ExtGState /ca 0.5 >>".to_owned(), None),
        ("<< /Type /ExtGState /SMask /None >>".to_owned(), None),
    ];
    let pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/ExtGState << /GS_MASK 5 0 R /GS_CLEAR 8 0 R >>",
        content,
        &extra,
    );
    let raster = PdfDocument::open(&DocumentSource::from_bytes(pdf)?)?.rasterize(1, 72, None)?;
    assert!(
        !raster
            .warnings
            .iter()
            .any(|w| w.code == "PDF_SOFT_MASK_IGNORED"),
        "unexpected soft mask warning: {:?}",
        raster.warnings
    );
    assert_rgb_near(
        pixel_rgb(&raster.pixels, raster.width_px, 10, 20),
        [255, 128, 128],
        4,
        "alpha masked left",
    );
    assert_rgb_near(
        pixel_rgb(&raster.pixels, raster.width_px, 38, 20),
        [255, 255, 255],
        2,
        "alpha masked right empty",
    );
    assert_rgb_near(
        pixel_rgb(&raster.pixels, raster.width_px, 30, 20),
        [0, 0, 255],
        2,
        "cleared soft mask",
    );
    Ok(())
}

#[test]
fn soft_mask_luminosity_with_backdrop_transfer_and_bands() -> Result<(), DocsightError> {
    let group_stream = b"1 1 1 rg 0 0 32 64 re f";
    let content = b"/GS_LUM gs 1 0 0 rg 0 0 64 64 re f";
    let extra_no_tr = [
        (
            "<< /Type /ExtGState /SMask << /Type /Mask /S /Luminosity /G 6 0 R /BC [0.2 0.2 0.2] >> >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 64 64] /Group << /S /Transparency /CS /DeviceRGB >> /Length {} >>",
                group_stream.len()
            ),
            Some(group_stream.to_vec()),
        ),
    ];
    let pdf_no_tr = simple_page_pdf(
        "[0 0 64 64]",
        "/ExtGState << /GS_LUM 5 0 R >>",
        content,
        &extra_no_tr,
    );
    let doc_no_tr = PdfDocument::open(&DocumentSource::from_bytes(pdf_no_tr)?)?;
    let prepared = doc_no_tr.prepare_page_render(1, 72, None)?;
    assert!(
        !prepared
            .warnings()
            .iter()
            .any(|w| w.code == "PDF_SOFT_MASK_IGNORED")
    );
    let mut full_session = prepared.band_session(64)?;
    let full_pixels = full_session.render_band(0, 64)?.to_vec();
    let mut split_session = prepared.band_session(16)?;
    let mut split_pixels = Vec::new();
    for y in (0..64).step_by(16) {
        split_pixels.extend_from_slice(split_session.render_band(y, 16)?);
    }
    assert_eq!(full_pixels, split_pixels);
    assert_rgb_near(
        pixel_rgb(&full_pixels, 64, 16, 32),
        [255, 0, 0],
        3,
        "luminosity white left",
    );
    assert_rgb_near(
        pixel_rgb(&full_pixels, 64, 48, 32),
        [255, 204, 204],
        4,
        "luminosity backdrop right",
    );

    let extra_with_tr = [
        (
            "<< /Type /ExtGState /SMask << /Type /Mask /S /Luminosity /G 6 0 R /BC [0.2 0.2 0.2] /TR 7 0 R >> >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 64 64] /Group << /S /Transparency /CS /DeviceRGB >> /Length {} >>",
                group_stream.len()
            ),
            Some(group_stream.to_vec()),
        ),
        (
            "<< /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>".to_owned(),
            None,
        ),
    ];
    let pdf_tr = simple_page_pdf(
        "[0 0 64 64]",
        "/ExtGState << /GS_LUM 5 0 R >>",
        content,
        &extra_with_tr,
    );
    let raster_tr =
        PdfDocument::open(&DocumentSource::from_bytes(pdf_tr)?)?.rasterize(1, 72, None)?;
    assert_rgb_near(
        pixel_rgb(&raster_tr.pixels, raster_tr.width_px, 16, 32),
        [255, 255, 255],
        3,
        "inverted luminosity left",
    );
    assert_rgb_near(
        pixel_rgb(&raster_tr.pixels, raster_tr.width_px, 48, 32),
        [255, 51, 51],
        4,
        "inverted luminosity right",
    );
    Ok(())
}

#[test]
fn soft_mask_cycle_fails_closed() -> Result<(), DocsightError> {
    let cyclic_stream = b"/GS0 gs 0 0 10 10 re f";
    let extra = [
        (
            "<< /Type /ExtGState /SMask << /Type /Mask /S /Alpha /G 6 0 R >> >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 20 20] /Group << /S /Transparency /CS /DeviceRGB >> /Resources << /ExtGState << /GS0 5 0 R >> >> /Length {} >>",
                cyclic_stream.len()
            ),
            Some(cyclic_stream.to_vec()),
        ),
    ];
    let pdf = simple_page_pdf(
        "[0 0 20 20]",
        "/ExtGState << /GS0 5 0 R >>",
        b"/GS0 gs 0 0 20 20 re f",
        &extra,
    );
    let doc = PdfDocument::open(&DocumentSource::from_bytes(pdf)?)?;
    assert!(matches!(
        doc.rasterize(1, 72, None),
        Err(DocsightError::MalformedDocument { .. })
    ));
    Ok(())
}

#[test]
fn axial_and_radial_shadings_and_diagnostics() -> Result<(), DocsightError> {
    let axial_extra = [
        (
            "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [10 0 30 0] /Domain [0 1] /Extend [false true] /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >>".to_owned(),
            None,
        ),
    ];
    let axial_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/Shading << /Sh0 5 0 R >>",
        b"/Sh0 sh",
        &axial_extra,
    );
    let axial =
        PdfDocument::open(&DocumentSource::from_bytes(axial_pdf)?)?.rasterize(1, 72, None)?;
    assert!(
        !axial
            .warnings
            .iter()
            .any(|w| w.code == "PDF_SHADING_UNSUPPORTED")
    );
    assert_rgb_near(
        pixel_rgb(&axial.pixels, 40, 5, 20),
        [255, 255, 255],
        2,
        "axial unextended start",
    );
    let near_start = pixel_rgb(&axial.pixels, 40, 12, 20);
    assert!(
        near_start[0] > 180 && near_start[2] < 80,
        "axial start={near_start:?}"
    );
    assert_rgb_near(
        pixel_rgb(&axial.pixels, 40, 20, 20),
        [128, 0, 128],
        10,
        "axial mid",
    );
    assert_rgb_near(
        pixel_rgb(&axial.pixels, 40, 35, 20),
        [0, 0, 255],
        3,
        "axial extended end",
    );

    let radial_extra = [
        (
            "<< /ShadingType 3 /ColorSpace /DeviceRGB /Coords [20 20 2 20 20 18] /Extend [false true] /Function [6 0 R 7 0 R 8 0 R] >>".to_owned(),
            None,
        ),
        ("<< /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>".to_owned(), None),
        ("<< /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 1 >>".to_owned(), None),
        ("<< /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [0] /N 1 >>".to_owned(), None),
    ];
    let radial_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/Shading << /Sh0 5 0 R >>",
        b"/Sh0 sh",
        &radial_extra,
    );
    let radial =
        PdfDocument::open(&DocumentSource::from_bytes(radial_pdf)?)?.rasterize(1, 72, None)?;
    assert!(
        !radial
            .warnings
            .iter()
            .any(|w| w.code == "PDF_SHADING_UNSUPPORTED")
    );
    let inner_hole = pixel_rgb(&radial.pixels, 40, 20, 20);
    let inner_edge = pixel_rgb(&radial.pixels, 40, 20, 17);
    let rim = pixel_rgb(&radial.pixels, 40, 20, 3);
    assert_rgb_near(
        inner_hole,
        [255, 255, 255],
        2,
        "radial unextended inner hole",
    );
    assert!(
        inner_edge[0] > 210 && inner_edge[1] < 50,
        "radial inner edge={inner_edge:?}"
    );
    assert!(rim[1] > 200 && rim[0] < 60, "radial rim={rim:?}");

    let degenerate_extra = [(
        "<< /ShadingType 3 /ColorSpace /DeviceRGB /Coords [20 20 5 20 20 5] /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >>".to_owned(),
        None,
    )];
    let degenerate_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/Shading << /Sh0 5 0 R >>",
        b"/Sh0 sh",
        &degenerate_extra,
    );
    let _ =
        PdfDocument::open(&DocumentSource::from_bytes(degenerate_pdf)?)?.rasterize(1, 72, None)?;

    let unsupported_extra = [(
        "<< /ShadingType 4 /ColorSpace /DeviceRGB /BitsPerCoordinate 8 /BitsPerComponent 8 /BitsPerFlag 8 /Decode [0 1 0 1 0 1 0 1 0 1] /Length 1 >>".to_owned(),
        Some(vec![0]),
    )];
    let unsupported_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/Shading << /Sh0 5 0 R >>",
        b"/Sh0 sh",
        &unsupported_extra,
    );
    let unsupported =
        PdfDocument::open(&DocumentSource::from_bytes(unsupported_pdf)?)?.rasterize(1, 72, None)?;
    assert!(
        unsupported
            .warnings
            .iter()
            .any(|w| w.code == "PDF_SHADING_UNSUPPORTED")
    );

    let icc_data = zlib_compress(b"icc-rgb")?;
    let icc_extra = [
        (
            "<< /ShadingType 2 /ColorSpace [/ICCBased 6 0 R] /Coords [0 0 40 0] /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 1 0] /N 1 >> >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /N 3 /Alternate /DeviceRGB /Filter /FlateDecode /Length {} >>",
                icc_data.len()
            ),
            Some(icc_data),
        ),
    ];
    let icc_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/Shading << /Sh0 5 0 R >>",
        b"/Sh0 sh",
        &icc_extra,
    );
    let icc_raster =
        PdfDocument::open(&DocumentSource::from_bytes(icc_pdf)?)?.rasterize(1, 72, None)?;
    assert!(
        icc_raster
            .warnings
            .iter()
            .any(|w| w.code == "PDF_ICC_ALTERNATE_USED")
    );
    Ok(())
}

#[test]
fn tiling_patterns_colored_uncolored_cycle_and_type_two() -> Result<(), DocsightError> {
    let colored_stream = b"1 0 0 rg 0 0 5 10 re f 0 0 1 rg 5 0 5 10 re f";
    let colored_extra = [(
        format!(
            "<< /Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 10 10] /XStep 10 /YStep 10 /Resources << >> /Length {} >>",
            colored_stream.len()
        ),
        Some(colored_stream.to_vec()),
    )];
    let colored_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/Pattern << /P1 5 0 R >>",
        b"/Pattern cs /P1 scn 0 0 40 40 re f",
        &colored_extra,
    );
    let colored =
        PdfDocument::open(&DocumentSource::from_bytes(colored_pdf)?)?.rasterize(1, 72, None)?;
    assert!(
        !colored
            .warnings
            .iter()
            .any(|w| w.code == "PDF_PATTERN_PAINT_UNSUPPORTED")
    );
    assert_rgb_near(
        pixel_rgb(&colored.pixels, 40, 2, 20),
        [255, 0, 0],
        2,
        "tile 0 red",
    );
    assert_rgb_near(
        pixel_rgb(&colored.pixels, 40, 7, 20),
        [0, 0, 255],
        2,
        "tile 0 blue",
    );
    assert_rgb_near(
        pixel_rgb(&colored.pixels, 40, 12, 20),
        [255, 0, 0],
        2,
        "tile 1 red",
    );
    assert_rgb_near(
        pixel_rgb(&colored.pixels, 40, 17, 20),
        [0, 0, 255],
        2,
        "tile 1 blue",
    );

    let uncolored_stream = b"0 0 5 10 re f";
    let uncolored_extra = [(
        format!(
            "<< /Type /Pattern /PatternType 1 /PaintType 2 /TilingType 1 /BBox [0 0 10 10] /XStep 10 /YStep 10 /Resources << >> /Length {} >>",
            uncolored_stream.len()
        ),
        Some(uncolored_stream.to_vec()),
    )];
    let uncolored_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/ColorSpace << /CSPat [/Pattern /DeviceRGB] >> /Pattern << /P2 5 0 R >>",
        b"/CSPat cs 0 1 0 /P2 scn 0 0 40 40 re f",
        &uncolored_extra,
    );
    let uncolored =
        PdfDocument::open(&DocumentSource::from_bytes(uncolored_pdf)?)?.rasterize(1, 72, None)?;
    assert!(
        !uncolored
            .warnings
            .iter()
            .any(|w| w.code == "PDF_PATTERN_PAINT_UNSUPPORTED")
    );
    assert_rgb_near(
        pixel_rgb(&uncolored.pixels, 40, 2, 20),
        [0, 255, 0],
        2,
        "uncolored tile 0",
    );
    assert_rgb_near(
        pixel_rgb(&uncolored.pixels, 40, 7, 20),
        [255, 255, 255],
        2,
        "uncolored gap 0",
    );
    assert_rgb_near(
        pixel_rgb(&uncolored.pixels, 40, 12, 20),
        [0, 255, 0],
        2,
        "uncolored tile 1",
    );

    let cyclic_stream = b"/Pattern cs /PCyc scn 0 0 10 10 re f";
    let cyclic_extra = [(
        format!(
            "<< /Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 10 10] /XStep 10 /YStep 10 /Resources << /Pattern << /PCyc 5 0 R >> >> /Length {} >>",
            cyclic_stream.len()
        ),
        Some(cyclic_stream.to_vec()),
    )];
    let cyclic_pdf = simple_page_pdf(
        "[0 0 20 20]",
        "/Pattern << /PCyc 5 0 R >>",
        b"/Pattern cs /PCyc scn 0 0 20 20 re f",
        &cyclic_extra,
    );
    let cyclic_doc = PdfDocument::open(&DocumentSource::from_bytes(cyclic_pdf)?)?;
    let cyclic_res = cyclic_doc.rasterize(1, 72, None);
    assert!(
        matches!(
            &cyclic_res,
            Err(DocsightError::MalformedDocument { message })
                | Err(DocsightError::MalformedDocumentAt { message, .. })
                if message.contains("cycle")
        ),
        "unexpected cyclic pattern result: {:?}",
        cyclic_res
            .as_ref()
            .map(|r| (r.width_px, r.height_px, &r.warnings))
    );

    let type2_extra = [
        (
            "<< /Type /Pattern /PatternType 2 /Shading 6 0 R >>".to_owned(),
            None,
        ),
        (
            "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 20 0] /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >>".to_owned(),
            None,
        ),
    ];
    let type2_pdf = simple_page_pdf(
        "[0 0 20 20]",
        "/Pattern << /PSh 5 0 R >>",
        b"/Pattern cs /PSh scn 0 0 20 20 re f",
        &type2_extra,
    );
    let type2 =
        PdfDocument::open(&DocumentSource::from_bytes(type2_pdf)?)?.rasterize(1, 72, None)?;
    assert!(
        !type2
            .warnings
            .iter()
            .any(|w| w.code == "PDF_PATTERN_PAINT_UNSUPPORTED")
    );
    let left = pixel_rgb(&type2.pixels, 20, 1, 10);
    let mid = pixel_rgb(&type2.pixels, 20, 10, 10);
    let right = pixel_rgb(&type2.pixels, 20, 18, 10);
    assert!(left[0] > 210 && left[2] < 45, "type2 left={left:?}");
    assert_rgb_near(mid, [128, 0, 128], 12, "type2 mid");
    assert!(right[2] > 210 && right[0] < 45, "type2 right={right:?}");
    Ok(())
}

#[test]
fn shading_type_one_and_pattern_type_two_matrix_background_stroke_and_extgstate()
-> Result<(), DocsightError> {
    let ps_fn = b"{ 0.0 }";
    let fn_extra = [
        (
            "<< /ShadingType 1 /ColorSpace /DeviceRGB /Domain [0 1 0 1] /Matrix [40 0 0 40 0 0] /Function 6 0 R >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /FunctionType 4 /Domain [0 1 0 1] /Range [0 1 0 1 0 1] /Length {} >>",
                ps_fn.len()
            ),
            Some(ps_fn.to_vec()),
        ),
    ];
    let fn_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/Shading << /Sh1 5 0 R >>",
        b"/Sh1 sh",
        &fn_extra,
    );
    let fn_raster =
        PdfDocument::open(&DocumentSource::from_bytes(fn_pdf)?)?.rasterize(1, 72, None)?;
    assert!(
        !fn_raster
            .warnings
            .iter()
            .any(|w| w.code == "PDF_SHADING_UNSUPPORTED")
    );
    let bottom_left = pixel_rgb(&fn_raster.pixels, 40, 2, 37);
    let top_right = pixel_rgb(&fn_raster.pixels, 40, 37, 2);
    let bottom_right = pixel_rgb(&fn_raster.pixels, 40, 37, 37);
    assert!(
        bottom_left[0] < 35 && bottom_left[1] < 35 && bottom_left[2] < 10,
        "type1 bottom_left={bottom_left:?}"
    );
    assert!(
        bottom_right[0] > 210 && bottom_right[1] < 35 && bottom_right[2] < 10,
        "type1 bottom_right={bottom_right:?}"
    );
    assert!(
        top_right[0] > 210 && top_right[1] > 210 && top_right[2] < 10,
        "type1 top_right={top_right:?}"
    );

    let pat2_extra = [
        (
            "<< /Type /Pattern /PatternType 2 /Matrix [1 0 0 1 10 0] /ExtGState << /Type /ExtGState /ca 0.5 >> /Shading 6 0 R >>".to_owned(),
            None,
        ),
        (
            "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 20 0] /Extend [false false] /Background [0 1 0] /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >>".to_owned(),
            None,
        ),
    ];
    let pat2_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/Pattern << /PSh2 5 0 R >>",
        b"/Pattern cs /PSh2 scn 0 0 40 20 re f /Pattern CS /PSh2 SCN 6 w 0 30 m 40 30 l S",
        &pat2_extra,
    );
    let pat2 = PdfDocument::open(&DocumentSource::from_bytes(pat2_pdf)?)?.rasterize(1, 72, None)?;
    assert!(
        !pat2
            .warnings
            .iter()
            .any(|w| w.code == "PDF_PATTERN_PAINT_UNSUPPORTED")
    );
    let bg_area = pixel_rgb(&pat2.pixels, 40, 4, 30);
    assert_rgb_near(
        bg_area,
        [128, 255, 128],
        10,
        "pattern2 background with ca 0.5",
    );
    let grad_start = pixel_rgb(&pat2.pixels, 40, 11, 30);
    assert_rgb_near(
        grad_start,
        [255, 128, 128],
        15,
        "pattern2 shifted red with ca 0.5",
    );
    let stroke_end = pixel_rgb(&pat2.pixels, 40, 29, 10);
    assert_rgb_near(
        stroke_end,
        [128, 128, 255],
        15,
        "pattern2 stroked blue with ca 0.5",
    );

    let pat2_bbox_extra = [
        (
            "<< /Type /Pattern /PatternType 2 /ExtGState << /Type /ExtGState /ca 0.5 >> /Shading 6 0 R >>".to_owned(),
            None,
        ),
        (
            "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 40 0] /BBox [10 0 30 40] /Extend [true true] /Background [0 1 0] /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >>".to_owned(),
            None,
        ),
    ];
    let pat2_bbox_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/Pattern << /PShBBox 5 0 R >>",
        b"/Pattern cs /PShBBox scn 0 0 40 40 re f",
        &pat2_bbox_extra,
    );
    let pat2_bbox =
        PdfDocument::open(&DocumentSource::from_bytes(pat2_bbox_pdf)?)?.rasterize(1, 72, None)?;
    assert_rgb_near(
        pixel_rgb(&pat2_bbox.pixels, 40, 4, 20),
        [128, 255, 128],
        10,
        "pattern2 outside shading BBox uses Background with ca 0.5",
    );
    assert_rgb_near(
        pixel_rgb(&pat2_bbox.pixels, 40, 20, 20),
        [191, 128, 191],
        15,
        "pattern2 inside shading BBox paints shading with ca 0.5",
    );

    let unsupported_pat2_extra = [
        (
            "<< /Type /Pattern /PatternType 2 /ExtGState << /Type /ExtGState /BM /Multiply >> /Shading 6 0 R >>".to_owned(),
            None,
        ),
        (
            "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 20 0] /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >>".to_owned(),
            None,
        ),
    ];
    let unsupported_pat2_pdf = simple_page_pdf(
        "[0 0 20 20]",
        "/Pattern << /PBad 5 0 R >>",
        b"/Pattern cs /PBad scn 0 0 20 20 re f",
        &unsupported_pat2_extra,
    );
    let unsupported_pat2 = PdfDocument::open(&DocumentSource::from_bytes(unsupported_pat2_pdf)?)?
        .rasterize(1, 72, None)?;
    assert!(
        unsupported_pat2
            .warnings
            .iter()
            .any(|w| w.code == "PDF_PATTERN_PAINT_UNSUPPORTED")
    );
    Ok(())
}

#[test]
fn annotation_appearances_states_flags_and_cycle() -> Result<(), DocsightError> {
    let green_ap = b"0 1 0 rg 0 0 10 10 re f";
    let blue_ap = b"0 0 1 rg 0 0 10 10 re f";
    let red_ap = b"1 0 0 rg 0 0 10 10 re f";
    let page_objects = [
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 60 60] /Resources << >> /Annots [4 0 R 5 0 R 6 0 R 7 0 R 8 0 R] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Stamp /Rect [5 30 25 50] /AP << /N 9 0 R >> >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Widget /Rect [30 30 50 50] /AS /On /AP << /N << /On 10 0 R /Off 11 0 R >> >> >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Widget /Rect [5 5 25 25] /AP << /N << /On 10 0 R /Off 11 0 R >> >> >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Stamp /Rect [30 5 40 25] /F 2 /AP << /N 11 0 R >> >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Stamp /Rect [42 5 55 25] /F 32 /AP << /N 11 0 R >> >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Length {} >>",
                green_ap.len()
            ),
            Some(green_ap.to_vec()),
        ),
        (
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Length {} >>",
                blue_ap.len()
            ),
            Some(blue_ap.to_vec()),
        ),
        (
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Length {} >>",
                red_ap.len()
            ),
            Some(red_ap.to_vec()),
        ),
    ];
    let raster = PdfDocument::open(&DocumentSource::from_bytes(build_pdf(&page_objects))?)?
        .rasterize(1, 72, None)?;
    assert_rgb_near(
        pixel_rgb(&raster.pixels, 60, 15, 20),
        [0, 255, 0],
        2,
        "single AP stream",
    );
    assert_rgb_near(
        pixel_rgb(&raster.pixels, 60, 40, 20),
        [0, 0, 255],
        2,
        "AS On AP state",
    );
    assert_rgb_near(
        pixel_rgb(&raster.pixels, 60, 15, 45),
        [255, 255, 255],
        2,
        "missing AS skipped",
    );
    assert_rgb_near(
        pixel_rgb(&raster.pixels, 60, 35, 45),
        [255, 255, 255],
        2,
        "Hidden flag skipped",
    );
    assert_rgb_near(
        pixel_rgb(&raster.pixels, 60, 48, 45),
        [255, 255, 255],
        2,
        "NoView flag skipped",
    );

    let cyclic_ap = b"/ApSelf Do";
    let cyclic_objects = [
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 40 40] /Resources << >> /Annots [4 0 R] >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Stamp /Rect [5 5 35 35] /AP << /N 5 0 R >> >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Resources << /XObject << /ApSelf 5 0 R >> >> /Length {} >>",
                cyclic_ap.len()
            ),
            Some(cyclic_ap.to_vec()),
        ),
    ];
    let cyclic_doc = PdfDocument::open(&DocumentSource::from_bytes(build_pdf(&cyclic_objects))?)?;
    let cyclic_res = cyclic_doc.rasterize(1, 72, None);
    assert!(
        matches!(
            &cyclic_res,
            Err(DocsightError::MalformedDocument { message })
                | Err(DocsightError::MalformedDocumentAt { message, .. })
                if message.contains("cycle")
        ),
        "unexpected cyclic AP result: {:?}",
        cyclic_res
            .as_ref()
            .map(|r| (r.width_px, r.height_px, &r.warnings))
    );
    Ok(())
}

#[test]
fn pdf_watermark_detection_all_signals_and_no_heading_false_positive() -> Result<(), DocsightError>
{
    let wm_ap = b"BT /F1 18 Tf 1 0 0 1 2 6 Tm (AP STAMP) Tj ET";
    let content = b"\
BT /F1 12 Tf 1 0 0 1 50 400 Tm (Quarterly survey summary row) Tj ET\n\
BT /F1 36 Tf 0 0 0 rg 1 0 0 1 50 450 Tm (Annual Title) Tj ET\n\
/Artifact << /Subtype /Watermark >> BDC BT /F1 24 Tf 1 0 0 1 50 398 Tm (VOID MARK) Tj ET EMC\n\
q /GSAlpha gs 0.5 0.5 0.5 rg BT /F1 36 Tf 0.7071 0.7071 -0.7071 0.7071 60 360 Tm (PREVIEW) Tj ET Q\n";
    let objects = [
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> /ExtGState << /GSAlpha 6 0 R >> >> /Contents 4 0 R /Annots [7 0 R 8 0 R] >>".to_owned(),
            None,
        ),
        (
            format!("<< /Length {} >>", content.len()),
            Some(content.to_vec()),
        ),
        ("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(), None),
        ("<< /Type /ExtGState /ca 0.3 >>".to_owned(), None),
        (
            "<< /Type /Annot /Subtype /Watermark /Rect [100 350 300 420] /Contents (SAMPLE COPY) >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Annot /Subtype /Watermark /Rect [100 200 300 260] /AP << /N 9 0 R >> >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 200 60] /Resources << /Font << /F1 5 0 R >> >> /Length {} >>",
                wm_ap.len()
            ),
            Some(wm_ap.to_vec()),
        ),
    ];
    let doc_bytes = build_pdf(&objects);
    let doc = PdfDocument::open(&DocumentSource::from_bytes(doc_bytes.clone())?)?.to_document()?;
    let repeated = PdfDocument::open(&DocumentSource::from_bytes(doc_bytes)?)?.to_document()?;
    assert_eq!(doc.pages[0].overlays, repeated.pages[0].overlays);

    let watermarks: Vec<_> = doc.pages[0]
        .overlays
        .iter()
        .filter(|o| o.kind == OverlayKind::Watermark)
        .collect();
    assert_eq!(watermarks.len(), 4, "watermarks={watermarks:?}");

    let annot_wm = watermarks
        .iter()
        .find(|o| o.text == "SAMPLE COPY")
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: "SAMPLE COPY".to_owned(),
        })?;
    assert_eq!(annot_wm.subtype.as_deref(), Some("Watermark"));
    assert_eq!(annot_wm.confidence, Some(1.0));

    let ap_wm = watermarks
        .iter()
        .find(|o| o.text == "AP STAMP")
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: "AP STAMP".to_owned(),
        })?;
    assert_eq!(ap_wm.subtype.as_deref(), Some("Watermark"));
    assert_eq!(ap_wm.confidence, Some(1.0));

    let artifact_wm = watermarks
        .iter()
        .find(|o| o.text == "VOID MARK")
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: "VOID MARK".to_owned(),
        })?;
    assert_eq!(artifact_wm.subtype.as_deref(), Some("Artifact/Watermark"));
    assert_eq!(artifact_wm.confidence, Some(0.98));

    let inferred_wm = watermarks
        .iter()
        .find(|o| o.text == "PREVIEW")
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: "PREVIEW".to_owned(),
        })?;
    assert_eq!(inferred_wm.subtype.as_deref(), Some("inferred_watermark"));
    assert_eq!(inferred_wm.confidence, Some(0.75));
    assert!(
        doc.warnings
            .iter()
            .any(|w| w.code == "PDF_WATERMARK_INFERRED")
    );

    assert!(!watermarks.iter().any(|o| o.text == "Annual Title"));

    let block_texts: String = doc
        .blocks
        .iter()
        .map(|b| b.text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(block_texts.contains("Quarterly survey summary row"));
    assert!(!block_texts.contains("VOID MARK"));

    let _ = Rect::new(0.0, 0.0, 1.0, 1.0)?;
    Ok(())
}

#[test]
fn icc_based_without_alternate_fails_closed_in_shading_and_soft_mask() -> Result<(), DocsightError>
{
    let icc_data = zlib_compress(b"icc-no-alt")?;
    let shading_extra = [
        (
            "<< /ShadingType 2 /ColorSpace [/ICCBased 6 0 R] /Coords [0 0 40 0] /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 1 0] /N 1 >> >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /N 3 /Filter /FlateDecode /Length {} >>",
                icc_data.len()
            ),
            Some(icc_data.clone()),
        ),
    ];
    let shading_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/Shading << /Sh0 5 0 R >>",
        b"/Sh0 sh",
        &shading_extra,
    );
    let shading_res =
        PdfDocument::open(&DocumentSource::from_bytes(shading_pdf)?)?.rasterize(1, 72, None);
    assert!(matches!(
        shading_res,
        Err(DocsightError::UnsupportedFeature { .. })
    ));

    let group_stream = b"1 1 1 rg 0 0 20 20 re f";
    for mask_dict in [
        "<< /Type /ExtGState /SMask << /Type /Mask /S /Luminosity /G 6 0 R /BC [0.2 0.2 0.2] >> >>",
        "<< /Type /ExtGState /SMask << /Type /Mask /S /Alpha /G 6 0 R >> >>",
    ] {
        let mask_extra = [
            (mask_dict.to_owned(), None),
            (
                format!(
                    "<< /Type /XObject /Subtype /Form /BBox [0 0 20 20] /Group << /S /Transparency /CS [/ICCBased 7 0 R] >> /Length {} >>",
                    group_stream.len()
                ),
                Some(group_stream.to_vec()),
            ),
            (
                format!("<< /N 3 /Filter /FlateDecode /Length {} >>", icc_data.len()),
                Some(icc_data.clone()),
            ),
        ];
        let mask_pdf = simple_page_pdf(
            "[0 0 20 20]",
            "/ExtGState << /GS0 5 0 R >>",
            b"/GS0 gs 1 0 0 rg 0 0 20 20 re f",
            &mask_extra,
        );
        let mask_res =
            PdfDocument::open(&DocumentSource::from_bytes(mask_pdf)?)?.rasterize(1, 72, None);
        assert!(
            matches!(mask_res, Err(DocsightError::UnsupportedFeature { .. })),
            "expected UnsupportedFeature for {mask_dict}"
        );
    }
    Ok(())
}

#[test]
fn standalone_large_light_or_translucent_headings_are_not_watermarks() -> Result<(), DocsightError>
{
    let content = b"\
BT /F1 36 Tf 0.75 0.75 0.75 rg 1 0 0 1 50 700 Tm (Light Heading) Tj ET\n\
q /GSAlpha gs 0 0 0 rg BT /F1 32 Tf 1 0 0 1 50 620 Tm (Faded Heading) Tj ET Q\n\
BT /F1 12 Tf 0 0 0 rg 1 0 0 1 50 400 Tm (Regular paragraph baseline text) Tj ET\n\
q /GSAlpha gs 0.75 0.75 0.75 rg BT /F1 32 Tf 1 0 0 1 50 398 Tm (OVERLAP) Tj ET Q\n";
    let extra = [
        (
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
            None,
        ),
        ("<< /Type /ExtGState /ca 0.3 >>".to_owned(), None),
    ];
    let pdf = simple_page_pdf(
        "[0 0 612 792]",
        "/Font << /F1 5 0 R >> /ExtGState << /GSAlpha 6 0 R >>",
        content,
        &extra,
    );
    let doc = PdfDocument::open(&DocumentSource::from_bytes(pdf)?)?.to_document()?;
    let watermarks: Vec<_> = doc.pages[0]
        .overlays
        .iter()
        .filter(|o| o.kind == OverlayKind::Watermark)
        .collect();
    assert_eq!(watermarks.len(), 1, "watermarks={watermarks:?}");
    assert_eq!(watermarks[0].text, "OVERLAP");
    assert_eq!(watermarks[0].confidence, Some(0.75));
    assert!(
        doc.warnings
            .iter()
            .any(|w| w.code == "PDF_WATERMARK_INFERRED")
    );

    let standalone_only = b"\
BT /F1 36 Tf 0.75 0.75 0.75 rg 1 0 0 1 50 700 Tm (Light Heading) Tj ET\n\
q /GSAlpha gs 0 0 0 rg BT /F1 32 Tf 1 0 0 1 50 620 Tm (Faded Heading) Tj ET Q\n";
    let standalone_pdf = simple_page_pdf(
        "[0 0 612 792]",
        "/Font << /F1 5 0 R >> /ExtGState << /GSAlpha 6 0 R >>",
        standalone_only,
        &extra,
    );
    let standalone_doc =
        PdfDocument::open(&DocumentSource::from_bytes(standalone_pdf)?)?.to_document()?;
    assert!(
        !standalone_doc.pages[0]
            .overlays
            .iter()
            .any(|o| o.kind == OverlayKind::Watermark)
    );
    assert!(
        !standalone_doc
            .warnings
            .iter()
            .any(|w| w.code == "PDF_WATERMARK_INFERRED")
    );
    Ok(())
}

#[test]
fn artifact_watermark_groups_stay_distinct_across_form_xobjects() -> Result<(), DocsightError> {
    let form_stream =
        b"/Artifact << /Subtype /Watermark >> BDC BT /F1 20 Tf 1 0 0 1 40 200 Tm (FORM MARK) Tj ET EMC";
    let page_stream = b"\
/Artifact << /Subtype /Watermark >> BDC BT /F1 20 Tf 1 0 0 1 40 400 Tm (PAGE MARK) Tj ET EMC\n\
/Fm1 Do\n";
    let extra = [
        (
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 400 400] /Resources << /Font << /F1 5 0 R >> >> /Length {} >>",
                form_stream.len()
            ),
            Some(form_stream.to_vec()),
        ),
    ];
    let pdf = simple_page_pdf(
        "[0 0 612 792]",
        "/Font << /F1 5 0 R >> /XObject << /Fm1 6 0 R >>",
        page_stream,
        &extra,
    );
    let doc = PdfDocument::open(&DocumentSource::from_bytes(pdf)?)?.to_document()?;
    let watermarks: Vec<_> = doc.pages[0]
        .overlays
        .iter()
        .filter(|o| o.kind == OverlayKind::Watermark)
        .collect();
    assert_eq!(watermarks.len(), 2, "watermarks={watermarks:?}");
    let mut texts: Vec<&str> = watermarks.iter().map(|o| o.text.as_str()).collect();
    texts.sort_unstable();
    assert_eq!(texts, vec!["FORM MARK", "PAGE MARK"]);
    Ok(())
}

fn s15_fixed_16_bytes(value: f64) -> [u8; 4] {
    ((value * 65_536.0).round() as i32).to_be_bytes()
}

fn build_test_icc_profile(color_space: &[u8; 4], tags: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut data = vec![0_u8; 132 + tags.len() * 12];
    data[8] = 2;
    data[12..16].copy_from_slice(b"mntr");
    data[16..20].copy_from_slice(color_space);
    data[20..24].copy_from_slice(b"XYZ ");
    data[36..40].copy_from_slice(b"acsp");
    data[128..132].copy_from_slice(&(tags.len() as u32).to_be_bytes());
    for (index, (sig, body)) in tags.iter().enumerate() {
        let offset = data.len() as u32;
        let size = body.len() as u32;
        let entry = 132 + index * 12;
        data[entry..entry + 4].copy_from_slice(sig);
        data[entry + 4..entry + 8].copy_from_slice(&offset.to_be_bytes());
        data[entry + 8..entry + 12].copy_from_slice(&size.to_be_bytes());
        data.extend_from_slice(body);
    }
    let total = data.len() as u32;
    data[0..4].copy_from_slice(&total.to_be_bytes());
    data
}

fn test_xyz_tag(x: f64, y: f64, z: f64) -> Vec<u8> {
    let mut tag = Vec::with_capacity(20);
    tag.extend_from_slice(b"XYZ ");
    tag.extend_from_slice(&[0; 4]);
    tag.extend_from_slice(&s15_fixed_16_bytes(x));
    tag.extend_from_slice(&s15_fixed_16_bytes(y));
    tag.extend_from_slice(&s15_fixed_16_bytes(z));
    tag
}

fn test_curv_gamma_tag(gamma: f64) -> Vec<u8> {
    let mut tag = Vec::with_capacity(14);
    tag.extend_from_slice(b"curv");
    tag.extend_from_slice(&[0; 4]);
    tag.extend_from_slice(&1_u32.to_be_bytes());
    tag.extend_from_slice(&((gamma * 256.0).round() as u16).to_be_bytes());
    tag
}

fn test_srgb_icc_v2() -> Vec<u8> {
    let trc = test_curv_gamma_tag(2.2);
    build_test_icc_profile(
        b"RGB ",
        &[
            (
                *b"rXYZ",
                test_xyz_tag(0.436_074_7, 0.222_504_5, 0.013_932_2),
            ),
            (
                *b"gXYZ",
                test_xyz_tag(0.385_064_9, 0.716_878_6, 0.097_104_5),
            ),
            (
                *b"bXYZ",
                test_xyz_tag(0.143_080_4, 0.060_616_9, 0.714_173_3),
            ),
            (*b"rTRC", trc.clone()),
            (*b"gTRC", trc.clone()),
            (*b"bTRC", trc),
        ],
    )
}

#[test]
fn soft_mask_inherits_caller_color_space_and_isolates_cache() -> Result<(), DocsightError> {
    let icc_z = zlib_compress(&test_srgb_icc_v2())?;
    let mask_stream = b"0 0 0 scn 0 0 20 40 re f";
    let xobj_stream = b"1 0 0 scn 0 0 40 40 re f";
    let content = b"/C1 CS /C1 cs q /E1 gs /X1 Do Q";
    let extra = [
        ("[/ICCBased 6 0 R]".to_owned(), None),
        (
            format!("<< /N 3 /Filter /FlateDecode /Length {} >>", icc_z.len()),
            Some(icc_z.clone()),
        ),
        (
            "<< /Type /ExtGState /SMask << /Type /Mask /G 8 0 R /S /Alpha >> >>".to_owned(),
            None,
        ),
        (
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 40 40] /Group << /S /Transparency /CS /DeviceRGB >> /Length {} >>",
                mask_stream.len()
            ),
            Some(mask_stream.to_vec()),
        ),
        (
            format!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 40 40] /Length {} >>",
                xobj_stream.len()
            ),
            Some(xobj_stream.to_vec()),
        ),
    ];
    let pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/ColorSpace << /C1 5 0 R >> /ExtGState << /E1 7 0 R >> /XObject << /X1 9 0 R >>",
        content,
        &extra,
    );
    let doc = PdfDocument::open(&DocumentSource::from_bytes(pdf)?)?;
    let raster = doc.rasterize(1, 72, None)?;
    assert!(
        !raster
            .warnings
            .iter()
            .any(|w| w.code == "PDF_SOFT_MASK_IGNORED"),
        "unexpected warning: {:?}",
        raster.warnings
    );
    assert_rgb_near(
        pixel_rgb(&raster.pixels, 40, 10, 20),
        [255, 0, 0],
        3,
        "inherited smask left opaque",
    );
    assert_rgb_near(
        pixel_rgb(&raster.pixels, 40, 30, 20),
        [255, 255, 255],
        2,
        "inherited smask right transparent",
    );

    let mismatched_content = b"/C1 cs q /E1 gs /X1 Do Q /DeviceGray cs q /E1 gs /X1 Do Q";
    let mismatched_pdf = simple_page_pdf(
        "[0 0 40 40]",
        "/ColorSpace << /C1 5 0 R >> /ExtGState << /E1 7 0 R >> /XObject << /X1 9 0 R >>",
        mismatched_content,
        &extra,
    );
    let mismatched_doc = PdfDocument::open(&DocumentSource::from_bytes(mismatched_pdf)?)?;
    assert!(matches!(
        mismatched_doc.rasterize(1, 72, None),
        Err(DocsightError::MalformedDocument { .. } | DocsightError::MalformedDocumentAt { .. })
    ));
    Ok(())
}

#[test]
fn icc_matrix_trc_without_alternate_renders_vector_image_and_gray() -> Result<(), DocsightError> {
    let rgb_icc_z = zlib_compress(&test_srgb_icc_v2())?;
    let gray_icc_z = zlib_compress(&build_test_icc_profile(
        b"GRAY",
        &[(*b"kTRC", test_curv_gamma_tag(2.2))],
    ))?;
    let img_z = zlib_compress(&[255, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0])?;
    let content = b"/CsRgb cs 0 0.5 1 scn 0 0 20 40 re f q 20 0 0 40 20 0 cm /ImRgb Do Q /CsGray cs 0.5 scn 40 0 20 40 re f";
    let extra = [
        ("[/ICCBased 6 0 R]".to_owned(), None),
        (
            format!(
                "<< /N 3 /Filter /FlateDecode /Length {} >>",
                rgb_icc_z.len()
            ),
            Some(rgb_icc_z),
        ),
        ("[/ICCBased 8 0 R]".to_owned(), None),
        (
            format!(
                "<< /N 1 /Filter /FlateDecode /Length {} >>",
                gray_icc_z.len()
            ),
            Some(gray_icc_z),
        ),
        (
            format!(
                "<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace 5 0 R /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>",
                img_z.len()
            ),
            Some(img_z),
        ),
    ];
    let pdf = simple_page_pdf(
        "[0 0 60 40]",
        "/ColorSpace << /CsRgb 5 0 R /CsGray 7 0 R >> /XObject << /ImRgb 9 0 R >>",
        content,
        &extra,
    );
    let doc = PdfDocument::open(&DocumentSource::from_bytes(pdf)?)?;
    let raster = doc.rasterize(1, 72, None)?;
    assert!(
        !raster
            .warnings
            .iter()
            .any(|w| w.code == "PDF_ICC_ALTERNATE_USED"),
        "unexpected ICC alternate warning: {:?}",
        raster.warnings
    );
    assert_rgb_near(
        pixel_rgb(&raster.pixels, 60, 10, 20),
        [0, 128, 255],
        4,
        "ICC RGB vector fill",
    );
    assert_rgb_near(
        pixel_rgb(&raster.pixels, 60, 30, 20),
        [255, 0, 0],
        3,
        "ICC RGB image",
    );
    assert_rgb_near(
        pixel_rgb(&raster.pixels, 60, 50, 20),
        [128, 128, 128],
        3,
        "ICC GRAY vector fill",
    );
    Ok(())
}

#[test]
fn unsupported_cmyk_icc_allows_inspect_with_warning_but_fails_render() -> Result<(), DocsightError>
{
    let cmyk_icc_z = zlib_compress(b"cmyk-clut-placeholder")?;
    let content = b"/CsCmyk cs 0.1 0.2 0.3 0.4 scn 0 0 20 20 re f BT /F1 12 Tf 4 4 Td (Row) Tj ET";
    let extra = [
        ("[/ICCBased 6 0 R]".to_owned(), None),
        (
            format!(
                "<< /N 4 /Filter /FlateDecode /Length {} >>",
                cmyk_icc_z.len()
            ),
            Some(cmyk_icc_z),
        ),
        (
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
            None,
        ),
    ];
    let pdf = simple_page_pdf(
        "[0 0 60 40]",
        "/ColorSpace << /CsCmyk 5 0 R >> /Font << /F1 7 0 R >>",
        content,
        &extra,
    );
    let doc = PdfDocument::open(&DocumentSource::from_bytes(pdf)?)?;
    let page = doc.page(1)?;
    assert_eq!(page.spans[0].text, "Row");
    assert!(
        page.warnings
            .iter()
            .any(|w| w.code == "PDF_COLOR_SPACE_UNSUPPORTED"),
        "expected PDF_COLOR_SPACE_UNSUPPORTED, got {:?}",
        page.warnings
    );
    assert!(matches!(
        doc.rasterize(1, 72, None),
        Err(DocsightError::UnsupportedFeature { .. })
    ));
    Ok(())
}
