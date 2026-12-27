#[path = "../../../fixtures/pdf_fixture.rs"]
mod pdf_fixture;

use docsight_core::{DocsightError, DocumentSource, Rect};
use docsight_pdf::{
    PdfDocument, PdfTraceDisplayOperation, PdfTraceLineCap, PdfTraceLineJoin, PdfTraceResourceKind,
};
use pdf_fixture::{build_outline_pdf, build_pdf, sample_pdf, sample_pdf_outlined};

#[test]
fn reconstructs_all_synthetic_measurements() -> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::from_bytes(
        include_bytes!("../../../fixtures/validation/synthetic_table.pdf").to_vec(),
    )?;
    let document = PdfDocument::open(&source)?.to_document()?;
    let tables = document.tables().collect::<Vec<_>>();
    assert_eq!(tables.len(), 1);
    let (block, table) = tables[0];
    assert_eq!(block.id.as_str(), "tbl_4a65916a4d36e2ccc570158c5302585f");
    assert_eq!((table.rows, table.columns), (25, 12));
    assert_eq!(table.detector.as_deref(), Some("ruled"));
    let expected = [
        "3,8 10,0 8,0 9,0 2,9 14,3",
        "18,0 10,0 5,2 4,6 13,8 13,0",
        "5,9 7,0 10,5 14,7 4,7 2,9",
        "9,0 5,7 17,0 3,8 13,0 14,9",
        "6,1 13,2 14,8 13,8 18,4 5,9",
        "8,2 15,2 17,4 8,2 13,5 17,2",
        "18,1 4,0 7,0 16,8 18,3 18,4",
        "5,9 15,5 15,8 10,5 6,2 7,5",
        "10,0 9,0 7,5 12,5 4,0 15,5",
        "3,8 2,8 13,8 12,8 10,5 4,3",
        "17,1 3,0 4,5 6,2 7,7 7,9",
        "15,0 4,3 17,0 15,5 13,5 16,6",
        "16,6 3,5 8,8 17,6 15,4 8,0",
        "14,9 5,7 18,1 17,7 5,5 13,5",
        "3,8 16,0 3,3 18,3 16,0 13,0",
        "5,8 16,6 7,0 11,4 8,8 7,4",
        "13,0 15,2 16,6 15,8 18,6 6,4",
        "8,8 15,0 17,8 3,8 16,4 17,4",
        "5,7 7,6 8,6 9,0 11,8 14,3",
        "17,0 13,2 4,5 17,6 3,4 18,2",
    ];
    for (row, values) in expected.iter().enumerate() {
        for (column, expected) in values.split_whitespace().enumerate() {
            let cells = table
                .cells
                .iter()
                .filter(|cell| cell.row as usize == row + 3 && cell.column as usize == column + 1)
                .collect::<Vec<_>>();
            assert_eq!(cells.len(), 1);
            assert_eq!(cells[0].text, expected, "row {row}, column {column}");
            assert_eq!((cells[0].row_span, cells[0].column_span), (1, 1));
        }
    }
    assert!(
        table
            .cells
            .iter()
            .any(|cell| cell.text == "EVENT A: 05/09" && cell.column_span == 2)
    );
    assert!(
        table
            .cells
            .iter()
            .any(|cell| cell.row == 1 && cell.column == 0 && cell.text == "GRUPO:")
    );
    assert!(
        table
            .cells
            .iter()
            .any(|cell| cell.row == 2 && cell.column == 1 && cell.text == "A1")
    );
    assert!(
        !table
            .cells
            .iter()
            .any(|cell| cell.text.contains("DATA DE") || cell.text.contains("1_P.A"))
    );
    Ok(())
}

fn build_pdf_with_objects(objects: &[String]) -> Vec<u8> {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{}\nendobj\n", index + 1, object).as_bytes());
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

#[test]
fn inspects_page_geometry_and_text_spans() -> Result<(), DocsightError> {
    let source = DocumentSource::from_bytes(sample_pdf())?;
    let document = PdfDocument::open(&source)?;
    let info = document.info()?;
    assert_eq!(info.page_count, 1);
    assert_eq!(info.pages[0].width_pt, 200.0);
    assert_eq!(info.pages[0].height_pt, 100.0);
    let page = document.page(1)?;
    assert_eq!(page.number, 1);
    assert!(page.spans.iter().any(|span| span.text == "Hello DOCSIGHT"));
    assert!(page.spans.iter().all(|span| span.confidence == 0.75));
    assert_eq!(page.warnings[0].code, "PDF_FONT_OUTLINE_MISSING");
    Ok(())
}

#[test]
fn page_projection_matches_trace_and_reuses_page_parsing() -> Result<(), DocsightError> {
    let source = DocumentSource::from_bytes(sample_pdf_outlined())?;
    let document = PdfDocument::open(&source)?;
    let page = document.page(1)?;
    let trace = document.trace_page(1)?;
    assert_eq!(page.number, trace.number);
    assert_eq!(page.width_pt, trace.width_pt);
    assert_eq!(page.height_pt, trace.height_pt);
    assert_eq!(page.spans, trace.spans);
    assert_eq!(page.warnings, trace.warnings);
    assert_eq!(document.page(1)?, page);
    assert_eq!(document.trace_page(1)?, trace);
    let raster = document.rasterize(1, 144, None)?;
    assert_eq!(raster.page, page.number);
    assert_eq!(
        raster.bbox,
        Rect::new(0.0, 0.0, page.width_pt, page.height_pt)?
    );
    Ok(())
}

#[test]
fn creates_stable_span_identifiers() -> Result<(), DocsightError> {
    let source = DocumentSource::from_bytes(sample_pdf())?;
    let first = PdfDocument::open(&source)?.page(1)?;
    let second = PdfDocument::open(&source)?.page(1)?;
    assert_eq!(first.spans[0].id, second.spans[0].id);
    Ok(())
}

#[test]
fn renders_full_page_and_crop_with_expected_dimensions() -> Result<(), DocsightError> {
    let source = DocumentSource::from_bytes(sample_pdf_outlined())?;
    let document = PdfDocument::open(&source)?;
    let page = document.rasterize(1, 144, None)?;
    assert_eq!((page.width_px, page.height_px), (400, 200));
    assert_eq!(&page.png[..8], b"\x89PNG\r\n\x1a\n");
    let crop = document.rasterize(1, 144, Some(Rect::new(10.0, 10.0, 110.0, 60.0)?))?;
    assert_eq!((crop.width_px, crop.height_px), (200, 100));
    assert_eq!(&crop.png[..8], b"\x89PNG\r\n\x1a\n");
    Ok(())
}

#[test]
fn rejects_invalid_page_dpi_and_crop() -> Result<(), DocsightError> {
    let source = DocumentSource::from_bytes(sample_pdf())?;
    let document = PdfDocument::open(&source)?;
    assert!(matches!(
        document.page(2),
        Err(DocsightError::ObjectNotFound { .. })
    ));
    assert!(matches!(
        document.rasterize(1, 35, None),
        Err(DocsightError::InvalidArgument { .. })
    ));
    let outside = Rect::new(0.0, 0.0, 201.0, 100.0)?;
    assert!(matches!(
        document.rasterize(1, 144, Some(outside)),
        Err(DocsightError::InvalidArgument { .. })
    ));
    Ok(())
}

#[test]
fn rejects_malformed_pdf_after_magic_sniffing() -> Result<(), DocsightError> {
    let source = DocumentSource::from_bytes(b"%PDF-1.7\nnot-a-document".to_vec())?;
    assert!(matches!(
        PdfDocument::open(&source),
        Err(DocsightError::MalformedDocument { .. })
    ));
    Ok(())
}

#[test]
fn normalizes_non_zero_media_box_coordinates() -> Result<(), DocsightError> {
    let bytes = build_pdf(
        "BT /F1 10 Tf 30 60 Td (Origin) Tj ET",
        "[10 20 210 120]",
        "",
    );
    let source = DocumentSource::from_bytes(bytes)?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert_eq!((page.width_pt, page.height_pt), (200.0, 100.0));
    assert_eq!(page.spans[0].bbox.x0, 20.0);
    assert_eq!(page.spans[0].bbox.y1, 62.0);
    Ok(())
}

#[test]
fn rejects_unsupported_stream_filters_explicitly() -> Result<(), DocsightError> {
    let bytes = build_pdf("BT ET", "[0 0 200 100]", "/Filter /DCTDecode");
    let source = DocumentSource::from_bytes(bytes)?;
    let error = PdfDocument::open(&source)?.page(1);
    assert!(matches!(
        error,
        Err(DocsightError::UnsupportedFeature { feature }) if feature.contains("DCTDecode")
    ));
    Ok(())
}

#[test]
fn decodes_flate_streams_and_exposes_span_provenance() -> Result<(), DocsightError> {
    let content = "BT /F1 12 Tf 20 70 Td (Compressed hello) Tj ET";
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    use std::io::Write as _;
    encoder
        .write_all(content.as_bytes())
        .map_err(|error| DocsightError::MalformedDocument {
            message: error.to_string(),
        })?;
    let compressed = encoder
        .finish()
        .map_err(|error| DocsightError::MalformedDocument {
            message: error.to_string(),
        })?;
    let mut objects: Vec<String> = Vec::new();
    objects.push("<< /Type /Catalog /Pages 2 0 R >>".to_owned());
    objects.push("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned());
    objects.push(
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>"
            .to_owned(),
    );
    objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned());
    objects.push(format!(
        "<< /Length {} /Filter /FlateDecode >>\nstream\n",
        compressed.len()
    ));
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        if index == 4 {
            pdf.extend_from_slice(format!("{} 0 obj\n{}", index + 1, object).as_bytes());
            pdf.extend_from_slice(&compressed);
            pdf.extend_from_slice(b"\nendstream\nendobj\n");
        } else {
            pdf.extend_from_slice(format!("{} 0 obj\n{}\nendobj\n", index + 1, object).as_bytes());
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

    let source = DocumentSource::from_bytes(pdf)?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert_eq!(page.spans.len(), 1);
    let span = &page.spans[0];
    assert_eq!(span.text, "Compressed hello");
    assert_eq!(span.font_name, "Helvetica");
    assert!(
        (span.baseline_y_pt - 30.0).abs() < 0.001,
        "{}",
        span.baseline_y_pt
    );
    let offset = span.source.offset.unwrap_or(0);
    let length = span.source.length.unwrap_or(0);
    assert!(
        length >= 2,
        "operator anchor length must cover the Tj token"
    );
    let anchored = &content[offset as usize..(offset + length) as usize];
    assert_eq!(anchored, "Tj");
    Ok(())
}

#[test]
fn rejects_a_malformed_encryption_dictionary() -> Result<(), DocsightError> {
    let pdf =
        String::from_utf8(sample_pdf()).map_err(|error| DocsightError::MalformedDocument {
            message: error.to_string(),
        })?;
    let encrypted = pdf.replace("/Root 1 0 R >>", "/Root 1 0 R /Encrypt 4 0 R >>");
    let source = DocumentSource::from_bytes(encrypted.into_bytes())?;
    assert!(
        matches!(
            PdfDocument::open(&source),
            Err(DocsightError::MalformedDocument { .. })
                | Err(DocsightError::MalformedDocumentAt { .. })
        ),
        "an Encrypt reference to a non-encryption object is malformed, not a password prompt"
    );
    Ok(())
}

#[test]
fn produces_byte_identical_rasters() -> Result<(), DocsightError> {
    let source = DocumentSource::from_bytes(sample_pdf_outlined())?;
    let document = PdfDocument::open(&source)?;
    let first = document.rasterize(1, 144, None)?;
    let second = document.rasterize(1, 144, None)?;
    assert_eq!(first.png, second.png);
    Ok(())
}

#[test]
fn executes_initial_text_path_and_transform_operators() -> Result<(), DocsightError> {
    let content = "q 1 0 0 1 0 0 cm 0 0 0 RG 2 w 10 10 m 60 90 140 10 190 90 c S Q BT /F1 10 Tf 1 0 0 1 20 70 Tm [(A) -100 (B)] TJ ET";
    let source = DocumentSource::from_bytes(build_outline_pdf(content, "[0 0 200 100]"))?;
    let document = PdfDocument::open(&source)?;
    let page = document.page(1)?;
    assert_eq!(
        page.spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        "AB"
    );
    let raster = document.rasterize(1, 144, None)?;
    assert_eq!((raster.width_px, raster.height_px), (400, 200));
    Ok(())
}

#[test]
fn composes_page_and_text_matrices_in_pdf_order() -> Result<(), DocsightError> {
    let content = "0.5 0 0 -0.5 0 100 cm BT /F1 10 Tf 20 20 Td (A) Tj ET";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    let span = &page.spans[0];
    assert!((span.bbox.x0 - 10.0).abs() < 0.001);
    assert!((span.bbox.y0 - 9.0).abs() < 0.001);
    Ok(())
}

#[test]
fn rejects_unknown_content_operators() -> Result<(), DocsightError> {
    let source = DocumentSource::from_bytes(build_pdf("1 unsupported", "[0 0 10 10]", ""))?;
    let error = PdfDocument::open(&source)?.page(1);
    assert!(matches!(
        error,
        Err(DocsightError::UnsupportedFeature { feature }) if feature.contains("unsupported")
    ));
    Ok(())
}

#[test]
fn reports_typed_content_error_location() -> Result<(), DocsightError> {
    let content = "BT /F1 10 Tf 20 Td (Hello) Tj ET";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let error = match PdfDocument::open(&source)?.page(1) {
        Err(error) => error,
        Ok(_) => {
            return Err(DocsightError::VerificationFailed {
                message: "malformed content was accepted".to_owned(),
            });
        }
    };
    let location = error
        .error_location()
        .ok_or_else(|| DocsightError::VerificationFailed {
            message: "typed error location is missing".to_owned(),
        })?;
    assert_eq!(location.page, Some(1));
    assert_eq!(location.object.as_deref(), Some("5 0 R"));
    assert_eq!(location.operator.as_deref(), Some("Td"));
    assert_eq!(location.offset, Some(16));
    Ok(())
}

#[test]
fn decodes_simple_truetype_text_through_to_unicode() -> Result<(), DocsightError> {
    let content = "BT /F1 12 Tf 20 70 Td (\\001\\002) Tj ET";
    let cmap = "begincmap\n2 beginbfchar\n<01> <00E9>\n<02> <4F60>\nendbfchar\nendcmap";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /TrueType /BaseFont /ABCDEF+Example-Bold /ToUnicode 6 0 R >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        format!("<< /Length {} >>\nstream\n{cmap}\nendstream", cmap.len()),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert_eq!(page.spans[0].text, "é你");
    assert_eq!(page.spans[0].font_name, "Example-Bold");
    assert!(page.spans[0].bold);
    assert_eq!(page.warnings[0].code, "PDF_FONT_OUTLINE_MISSING");
    Ok(())
}

#[test]
fn pads_odd_tounicode_hex_strings() -> Result<(), DocsightError> {
    let content = "BT /F1 12 Tf 20 70 Td (\\001) Tj ET";
    let cmap = "begincmap\n1 beginbfchar\n<01> <041>\nendbfchar\nendcmap";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /TrueType /BaseFont /Example /ToUnicode 6 0 R >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        format!("<< /Length {} >>\nstream\n{cmap}\nendstream", cmap.len()),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert_eq!(page.spans[0].text, "А");
    Ok(())
}

#[test]
fn resolves_indirect_contents_arrays() -> Result<(), DocsightError> {
    let first = "BT /F1 10 Tf 20 70 Td (Hello) Tj";
    let second = " ( world) Tj ET";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        "[6 0 R 7 0 R]".to_owned(),
        format!("<< /Length {} >>\nstream\n{first}\nendstream", first.len()),
        format!("<< /Length {} >>\nstream\n{second}\nendstream", second.len()),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert_eq!(
        page.spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        "Hello world"
    );
    Ok(())
}

#[test]
fn preserves_clipping_paths_in_native_rasterization() -> Result<(), DocsightError> {
    let content = "0 0 100 100 re W n 0 0 200 100 re f";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let document = PdfDocument::open(&source)?;
    let raster = document.rasterize(1, 72, None)?;
    let inside = (50usize * raster.width_px as usize + 50) * 3;
    let outside = (50usize * raster.width_px as usize + 150) * 3;
    assert_eq!(&raster.pixels[inside..inside + 3], &[0, 0, 0]);
    assert_eq!(&raster.pixels[outside..outside + 3], &[255, 255, 255]);
    Ok(())
}

#[test]
fn repeated_closepath_after_rectangle_is_a_noop() -> Result<(), DocsightError> {
    let content = "10 10 80 80 re h f";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 100 100]", ""))?;
    let raster = PdfDocument::open(&source)?.rasterize(1, 72, None)?;
    let pixel = (50usize * raster.width_px as usize + 50) * 3;
    assert_eq!(&raster.pixels[pixel..pixel + 3], &[0, 0, 0]);
    Ok(())
}

#[test]
fn applies_ext_graphics_state_alpha_without_approximation() -> Result<(), DocsightError> {
    let content = "q /GS0 gs 1 0 0 rg 10 10 80 80 re f Q";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /ExtGState << /GS0 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /ExtGState /ca 0.5 /CA 0.5 >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?;
    let page = document.page(1)?;
    assert!(page.warnings.is_empty());
    assert_eq!(page.spans.len(), 0);
    let raster = document.rasterize(1, 72, None)?;
    assert!(raster.warnings.is_empty());
    let pixel = (50usize * raster.width_px as usize + 50) * 3;
    assert_eq!(&raster.pixels[pixel..pixel + 3], &[255, 128, 128]);
    let trace = document.trace_page(1)?;
    assert!(trace.resources.iter().any(|resource| {
        resource.name == "GS0" && resource.kind == PdfTraceResourceKind::GraphicsState
    }));
    assert!(trace.operations.iter().any(|operation| matches!(
        operation,
        PdfTraceDisplayOperation::Fill {
            color_argb: 0x80ff_0000,
            ..
        }
    )));
    Ok(())
}

#[test]
fn renders_dash_cap_join_and_miter_styles_without_warning() -> Result<(), DocsightError> {
    let content = "q /GS0 gs 10 50 m 90 50 l S Q";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /ExtGState << /GS0 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /ExtGState /LW 4 /LC 0 /LJ 2 /ML 5 /D [[4 4] 0] >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?;
    let raster = document.rasterize(1, 72, None)?;
    assert!(raster.warnings.is_empty());
    let painted = (50usize * raster.width_px as usize + 12) * 3;
    let gap = (50usize * raster.width_px as usize + 15) * 3;
    assert_eq!(&raster.pixels[painted..painted + 3], &[0, 0, 0]);
    assert_eq!(&raster.pixels[gap..gap + 3], &[255, 255, 255]);
    let trace = document.trace_page(1)?;
    assert!(trace.operations.iter().any(|operation| matches!(
        operation,
        PdfTraceDisplayOperation::Stroke {
            width_pt: 4.0,
            line_cap: PdfTraceLineCap::Butt,
            line_join: PdfTraceLineJoin::Bevel,
            miter_limit: 5.0,
            dash_pattern_pt,
            dash_phase_pt: 0.0,
            ..
        } if dash_pattern_pt == &[4.0, 4.0]
    )));
    Ok(())
}

#[test]
fn accepts_non_normal_blend_modes_with_visual_warning() -> Result<(), DocsightError> {
    let content = "/GS0 gs 10 10 80 80 re f";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /ExtGState << /GS0 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /ExtGState /BM /ColorDodge >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let raster = PdfDocument::open(&source)?.rasterize(1, 72, None)?;
    assert!(raster.warnings.iter().any(|warning| {
        warning.code == "PDF_BLEND_MODE_UNSUPPORTED"
            && warning.page == Some(1)
            && warning.message.contains("ColorDodge")
    }));
    Ok(())
}

#[test]
fn marks_text_spans_with_active_clipping_paths() -> Result<(), DocsightError> {
    let content = "0 0 100 100 re W n BT /F1 10 Tf 150 50 Td (Clipped) Tj ET";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert!(page.spans[0].clipped);
    Ok(())
}

#[test]
fn decodes_type0_font_through_to_unicode() -> Result<(), DocsightError> {
    let content = "BT /F1 12 Tf 20 70 Td <00010002> Tj ET";
    let cmap = "begincmap\n2 beginbfchar\n<0001> <0041>\n<0002> <0042>\nendbfchar\nendcmap";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 7 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type0 /BaseFont /ABCDEF+Example-Bold /Encoding /Identity-H /DescendantFonts [5 0 R] /ToUnicode 6 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /ABCDEF+Example-Bold /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{cmap}\nendstream", cmap.len()),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert_eq!(page.spans[0].text, "AB");
    assert_eq!(page.spans[0].font_name, "Example-Bold");
    assert!(page.spans[0].bold);
    Ok(())
}

#[test]
fn exposes_xobject_placements_as_image_blocks() -> Result<(), DocsightError> {
    let content = "q 100 0 0 50 10 20 cm /Im#30 Do Q";
    let objects: Vec<String> = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> /XObject << /Im0 5 0 R >> >> /Contents 6 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceCMYK /BitsPerComponent 8 /Length 4 >>\nstream\nabcd\nendstream".to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    let figures = document.figures().collect::<Vec<_>>();
    assert_eq!(figures.len(), 1);
    let block = figures[0].0;
    assert_eq!(block.page, Some(1));
    assert_eq!(block.bbox, Some(Rect::new(10.0, 30.0, 110.0, 80.0)?));
    assert_eq!(figures[0].1.resource_id.as_deref(), Some("Im0"));
    Ok(())
}

#[test]
fn renders_decoded_xobjects_without_placeholder() -> Result<(), DocsightError> {
    let content = "q 100 0 0 50 10 20 cm /Im0 Do Q";
    let objects: Vec<String> = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceCMYK /BitsPerComponent 8 /Length 4 >>\nstream\nabcd\nendstream".to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let raster = PdfDocument::open(&source)?.rasterize(1, 72, None)?;
    assert!(
        raster
            .pixels
            .chunks_exact(3)
            .any(|pixel| pixel != [255, 255, 255])
    );
    Ok(())
}

#[test]
fn parses_inline_image_and_rejects_truncated_inline_image() -> Result<(), DocsightError> {
    let content = "q 100 0 0 50 10 20 cm BI /W 1 /H 1 /BPC 8 /CS /RGB ID abc EI Q";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let raster = PdfDocument::open(&source)?.rasterize(1, 72, None)?;
    assert!(
        raster
            .pixels
            .chunks_exact(3)
            .any(|pixel| pixel == [b'a', b'b', b'c'])
    );
    let truncated = "q 100 0 0 50 10 20 cm BI /W 2 /H 2 /BPC 8 /CS /RGB ID abc EI Q";
    let bad_source = DocumentSource::from_bytes(build_pdf(truncated, "[0 0 200 100]", ""))?;
    let error = PdfDocument::open(&bad_source)?.page(1).err();
    assert!(
        matches!(
            error,
            Some(DocsightError::MalformedDocumentAt { ref location, .. })
                if location.page == Some(1) && location.operator.as_deref() == Some("BI")
        ),
        "truncated inline image data must fail closed with BI location, got {error:?}"
    );
    Ok(())
}

#[test]
fn ignores_empty_text_shows_without_invalid_geometry() -> Result<(), DocsightError> {
    let content = "BT /F1 10 Tf 20 70 Td () Tj (Hi) Tj ET";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert_eq!(page.spans.len(), 1);
    assert_eq!(page.spans[0].text, "Hi");
    let content = "BT /F1 10 Tf 20 70 Td [() (A)] TJ ET";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert_eq!(
        page.spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<String>(),
        "A"
    );
    Ok(())
}

#[test]
fn accepts_negative_and_zero_font_size() -> Result<(), DocsightError> {
    let content = "BT /F1 -10 Tf 20 70 Td (Mirror) Tj ET";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    assert_eq!(document.paragraphs().count(), 1);
    assert!(document.warnings.iter().any(|warning| {
        warning.code == "PDF_NEGATIVE_FONT_SIZE_VISUAL"
            && warning.page == Some(1)
            && warning.object.is_some()
    }));
    let trace = PdfDocument::open(&source)?.trace_page(1)?;
    assert!(matches!(
        trace.operations.as_slice(),
        [PdfTraceDisplayOperation::Text {
            mirrored_x: true,
            ..
        }]
    ));
    let content = "BT /F1 0 Tf 20 70 Td (Invisible) Tj ET";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert!(page.spans.is_empty());
    Ok(())
}

#[test]
fn accepts_negative_and_zero_horizontal_scale() -> Result<(), DocsightError> {
    let content = "BT /F1 10 Tf -100 Tz 20 70 Td (Mirror) Tj ET";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert_eq!(page.spans.len(), 1);
    assert_eq!(page.spans[0].text, "Mirror");
    assert!(page.spans[0].bbox.x1 > page.spans[0].bbox.x0);
    let trace = PdfDocument::open(&source)?.trace_page(1)?;
    assert!(matches!(
        trace.operations.as_slice(),
        [PdfTraceDisplayOperation::Text {
            mirrored_x: true,
            ..
        }]
    ));
    let content = "q -1 0 0 1 200 0 cm BT /F1 10 Tf -100 Tz 20 70 Td (Upright) Tj ET Q";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let trace = PdfDocument::open(&source)?.trace_page(1)?;
    assert!(matches!(
        trace.operations.as_slice(),
        [PdfTraceDisplayOperation::Text {
            mirrored_x: false,
            ..
        }]
    ));
    let content = "BT /F1 10 Tf 0 Tz 20 70 Td (Hi) Tj ET";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert!(page.spans.is_empty());
    Ok(())
}

#[test]
fn accepts_invisible_text_rendering_modes_for_extraction() -> Result<(), DocsightError> {
    for mode in [0, 1, 2, 3] {
        let content = format!("BT /F1 10 Tf {mode} Tr 20 70 Td (OCR) Tj ET");
        let source = DocumentSource::from_bytes(build_outline_pdf(&content, "[0 0 200 100]"))?;
        let document = PdfDocument::open(&source)?.to_document()?;
        assert_eq!(document.paragraphs().count(), 1, "mode {mode}");
        assert!(
            !document
                .warnings
                .iter()
                .any(|warning| warning.code == "PDF_CLIP_TEXT_VISUAL"),
            "mode {mode} must not emit a clip warning"
        );
        let raster = PdfDocument::open(&source)?.rasterize(1, 72, None)?;
        let painted = raster
            .pixels
            .chunks_exact(3)
            .any(|pixel| pixel != [255, 255, 255]);
        assert_eq!(painted, mode != 3, "mode {mode}");
    }
    let content = "BT /F1 10 Tf 5 Tr 20 70 Td (Clip) Tj ET";
    let source = DocumentSource::from_bytes(build_outline_pdf(content, "[0 0 200 100]"))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    assert_eq!(document.paragraphs().count(), 1);
    assert!(
        document
            .warnings
            .iter()
            .any(|warning| warning.code == "PDF_CLIP_TEXT_VISUAL" && warning.page == Some(1))
    );
    Ok(())
}

#[test]
fn accepts_raster_only_extgstate_entries_with_visual_warning() -> Result<(), DocsightError> {
    let content = "q /GS0 gs BT /F1 10 Tf 20 70 Td (Hello) Tj ET Q";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> /ExtGState << /GS0 4 0 R >> >> /Contents 6 0 R >>".to_owned(),
        "<< /Type /ExtGState /SA true >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    assert_eq!(document.paragraphs().count(), 1);
    assert!(document.warnings.iter().any(|warning| {
        warning.code == "PDF_EXTGSTATE_IGNORED"
            && warning.page == Some(1)
            && warning.message.contains("SA")
            && warning.object.is_some()
    }));
    Ok(())
}

#[test]
fn rejects_unknown_extgstate_entries() -> Result<(), DocsightError> {
    let content = "q /GS0 gs BT /F1 10 Tf 20 70 Td (Hello) Tj ET Q";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> /ExtGState << /GS0 4 0 R >> >> /Contents 6 0 R >>".to_owned(),
        "<< /Type /ExtGState /FutureKey 42 >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let error = match PdfDocument::open(&source)?.to_document() {
        Err(error) => error,
        Ok(_) => {
            return Err(DocsightError::VerificationFailed {
                message: "unknown ExtGState entry was accepted".to_owned(),
            });
        }
    };
    assert!(matches!(
        error,
        DocsightError::UnsupportedFeature { feature }
            if feature == "PDF ExtGState entry FutureKey"
    ));
    Ok(())
}

#[test]
fn accepts_soft_masks_for_extraction_with_visual_warning() -> Result<(), DocsightError> {
    let content = "q /GS0 gs BT /F1 10 Tf 20 70 Td (Hello) Tj ET Q";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> /ExtGState << /GS0 4 0 R >> >> /Contents 6 0 R >>".to_owned(),
        "<< /Type /ExtGState /SMask << /S /Luminosity >> >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    assert_eq!(document.paragraphs().count(), 1);
    assert!(document.warnings.iter().any(|warning| {
        warning.code == "PDF_SOFT_MASK_IGNORED"
            && warning.page == Some(1)
            && warning.object.is_some()
    }));
    Ok(())
}

#[test]
fn ignores_unused_soft_mask_resources_without_a_warning() -> Result<(), DocsightError> {
    let content = "BT /F1 10 Tf 20 70 Td (Hello) Tj ET";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> /ExtGState << /GS0 4 0 R >> >> /Contents 6 0 R >>".to_owned(),
        "<< /Type /ExtGState /SMask << /S /Luminosity >> >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    assert!(
        document
            .warnings
            .iter()
            .all(|warning| warning.code != "PDF_SOFT_MASK_IGNORED")
    );
    Ok(())
}

#[test]
fn ignores_soft_masks_on_invisible_text_without_a_warning() -> Result<(), DocsightError> {
    let content = "q /GS0 gs BT /F1 10 Tf 3 Tr 20 70 Td (Hidden) Tj ET Q";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> /ExtGState << /GS0 4 0 R >> >> /Contents 6 0 R >>".to_owned(),
        "<< /Type /ExtGState /SMask << /S /Luminosity >> >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    assert_eq!(document.paragraphs().count(), 1);
    assert!(
        document
            .warnings
            .iter()
            .all(|warning| warning.code != "PDF_SOFT_MASK_IGNORED")
    );
    Ok(())
}

#[test]
fn applies_font_from_ext_graphics_state() -> Result<(), DocsightError> {
    let content = "BT /F1 10 Tf /GS0 gs 20 70 Td (Hello) Tj ET";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 5 0 R >> /ExtGState << /GS0 4 0 R >> >> /Contents 6 0 R >>".to_owned(),
        "<< /Type /ExtGState /Font [7 0 R 20] >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Times-Bold >>".to_owned(),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert_eq!(page.spans[0].font_name, "Times-Bold");
    assert_eq!(page.spans[0].font_size_pt, 20.0);
    assert!(page.spans[0].bold);
    Ok(())
}

#[test]
fn accepts_named_color_spaces_for_extraction_with_visual_warning() -> Result<(), DocsightError> {
    let content = "q /C1 cs 0.5 sc 10 10 80 80 re f Q BT /F1 10 Tf 20 70 Td (Hello) Tj ET";
    let source = DocumentSource::from_bytes(build_outline_pdf(content, "[0 0 200 100]"))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    assert_eq!(document.paragraphs().count(), 1);
    assert!(document.warnings.iter().any(|warning| {
        warning.code == "PDF_COLOR_SPACE_UNSUPPORTED"
            && warning.page == Some(1)
            && warning.message.contains("C1")
            && warning.object.is_some()
    }));
    let raster = PdfDocument::open(&source)?.rasterize(1, 72, None)?;
    assert!(
        raster
            .warnings
            .iter()
            .any(|warning| warning.code == "PDF_COLOR_SPACE_UNSUPPORTED")
    );
    Ok(())
}

#[test]
fn accepts_pattern_paints_without_changing_text() -> Result<(), DocsightError> {
    let content = "q /Pattern cs /P1 scn 10 10 80 80 re f Q BT /F1 10 Tf 20 70 Td (Hello) Tj ET";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    assert_eq!(document.paragraphs().count(), 1);
    assert!(document.warnings.iter().any(|warning| {
        warning.code == "PDF_PATTERN_PAINT_UNSUPPORTED"
            && warning.page == Some(1)
            && warning.message.contains("P1")
            && warning.object.is_some()
    }));
    Ok(())
}

#[test]
fn accepts_type3_fonts_with_tounicode_for_extraction() -> Result<(), DocsightError> {
    let content = "BT /F1 12 Tf 20 70 Td (\\001) Tj ET";
    let cmap = "begincmap\n1 beginbfchar\n<01> <0041>\nendbfchar\nendcmap";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 7 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type3 /Name /C0 /ToUnicode 6 0 R >>".to_owned(),
        "<< /Type /FontDescriptor /FontName /C0 >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{cmap}\nendstream", cmap.len()),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    assert_eq!(document.paragraphs().count(), 1);
    assert!(
        document
            .warnings
            .iter()
            .any(|warning| warning.code == "PDF_FONT_OUTLINE_MISSING" && warning.page == Some(1))
    );
    Ok(())
}

#[test]
fn reads_cross_reference_streams_with_compressed_objects() -> Result<(), Box<dyn std::error::Error>>
{
    let content = "BT /F1 12 Tf 20 70 Td (Modern DOCSIGHT) Tj ET";
    for options in [
        pdf_fixture::ModernPdfOptions {
            compress_objects: true,
            predictor: true,
            incremental_update: false,
        },
        pdf_fixture::ModernPdfOptions {
            compress_objects: true,
            predictor: false,
            incremental_update: false,
        },
        pdf_fixture::ModernPdfOptions {
            compress_objects: false,
            predictor: true,
            incremental_update: false,
        },
        pdf_fixture::ModernPdfOptions {
            compress_objects: true,
            predictor: true,
            incremental_update: true,
        },
    ] {
        let bytes = pdf_fixture::build_modern_pdf(content, &options);
        let source = DocumentSource::from_bytes(bytes)?;
        let document = PdfDocument::open(&source)?.to_document()?;
        assert_eq!(document.pages.len(), 1);
        let text = document
            .paragraphs()
            .map(|(_, paragraph)| paragraph.text.clone())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            text.contains("Modern DOCSIGHT"),
            "compressed={} predictor={} incremental={} produced {text:?}",
            options.compress_objects,
            options.predictor,
            options.incremental_update
        );
    }
    Ok(())
}

#[test]
fn classic_and_modern_cross_references_agree_on_text() -> Result<(), Box<dyn std::error::Error>> {
    let content = "BT /F1 12 Tf 20 70 Td (Same Bytes) Tj ET";
    let classic = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let modern = DocumentSource::from_bytes(pdf_fixture::build_modern_pdf(
        content,
        &pdf_fixture::ModernPdfOptions::default(),
    ))?;
    let classic = PdfDocument::open(&classic)?.to_document()?;
    let modern = PdfDocument::open(&modern)?.to_document()?;
    let text = |document: &docsight_core::Document| {
        document
            .paragraphs()
            .map(|(_, paragraph)| paragraph.text.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(text(&classic), text(&modern));
    Ok(())
}

#[test]
fn degenerate_clipping_path_hides_content_instead_of_failing()
-> Result<(), Box<dyn std::error::Error>> {
    let content = "q 10 10 m 20 20 l W n 0 0 0 rg 0 0 200 100 re f Q";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let document = PdfDocument::open(&source)?;
    document.to_document()?;
    Ok(())
}

#[test]
fn decodes_ascii_filters_in_content_streams() -> Result<(), Box<dyn std::error::Error>> {
    let plain = "BT /F1 12 Tf 20 70 Td (Filtered) Tj ET";

    let hex = plain
        .bytes()
        .map(|byte| format!("{byte:02X}"))
        .collect::<String>()
        + ">";
    let source =
        DocumentSource::from_bytes(build_pdf(&hex, "[0 0 200 100]", "/Filter /ASCIIHexDecode"))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    assert!(
        document
            .paragraphs()
            .any(|(_, paragraph)| paragraph.text.contains("Filtered"))
    );

    let a85 = ascii85_encode(plain.as_bytes());
    let source =
        DocumentSource::from_bytes(build_pdf(&a85, "[0 0 200 100]", "/Filter /ASCII85Decode"))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    assert!(
        document
            .paragraphs()
            .any(|(_, paragraph)| paragraph.text.contains("Filtered"))
    );
    Ok(())
}

fn ascii85_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(4) {
        let mut group = [0_u8; 4];
        group[..chunk.len()].copy_from_slice(chunk);
        let value = u32::from_be_bytes(group);
        if chunk.len() == 4 && value == 0 {
            out.push('z');
            continue;
        }
        let mut symbols = [0_u8; 5];
        let mut remaining = value;
        for slot in symbols.iter_mut().rev() {
            *slot = (remaining % 85) as u8 + b'!';
            remaining /= 85;
        }
        for symbol in symbols.iter().take(chunk.len() + 1) {
            out.push(char::from(*symbol));
        }
    }
    out.push_str("~>");
    out
}

#[test]
fn inline_dictionary_values_do_not_confuse_the_tokenizer() -> Result<(), Box<dyn std::error::Error>>
{
    let content = concat!(
        "/Span<</ActualText<FEFF00A0>>>BDC\n",
        "BT /F1 12 Tf 20 70 Td (Marked) Tj ET\n",
        "EMC\n",
        "/Span<</Alt(a>>b)/Nested<</Deep<AB>>>>>BDC\n",
        "BT /F1 12 Tf 20 40 Td (Nested) Tj ET\n",
        "EMC"
    );
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    let text = document
        .paragraphs()
        .map(|(_, paragraph)| paragraph.text.clone())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(text.contains("Marked"), "got {text:?}");
    assert!(text.contains("Nested"), "got {text:?}");
    Ok(())
}

#[test]
fn overprint_is_recorded_as_a_visual_limitation_instead_of_failing()
-> Result<(), Box<dyn std::error::Error>> {
    let content = "/GS0 gs 0 0 0 rg 10 10 100 50 re f";
    let source = DocumentSource::from_bytes(build_pdf_with_extgstate(content))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    assert!(
        document
            .warnings
            .iter()
            .any(|warning| warning.message.contains("OP") || warning.code.contains("PDF")),
        "overprint must surface as a diagnostic: {:?}",
        document.warnings
    );
    Ok(())
}

fn build_pdf_with_extgstate(content: &str) -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> /ExtGState << /GS0 << /Type /ExtGState /OP true /op true >> >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{}\nendstream",
            content.len(),
            content
        ),
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{}\nendobj\n", index + 1, object).as_bytes());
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

#[test]
fn reports_unmapped_text_codes_as_reduced_text_fidelity() -> Result<(), Box<dyn std::error::Error>>
{
    let content = "BT /F1 12 Tf 20 70 Td (\\001\\002) Tj ET";
    let cmap = "begincmap\n1 beginbfchar\n<01> <0041>\nendbfchar\nendcmap";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /TrueType /BaseFont /Example /ToUnicode 6 0 R >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        format!("<< /Length {} >>\nstream\n{cmap}\nendstream", cmap.len()),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?.to_document()?;

    assert!(
        document
            .warnings
            .iter()
            .any(|warning| warning.code == "PDF_TEXT_CODE_UNMAPPED")
    );
    let capabilities = docsight_core::document_capabilities(&document);
    assert_eq!(
        capabilities.text,
        docsight_core::CoverageStatus::Approximated
    );

    let coverage = docsight_core::compute_coverage(&document, &source, None, true, 1.0)?;
    assert_eq!(
        coverage.global.text.status,
        docsight_core::CoverageStatus::Approximated
    );
    assert!(
        coverage
            .reason_codes
            .iter()
            .any(|code| code == "PDF_TEXT_CODE_UNMAPPED")
    );
    Ok(())
}

#[test]
fn reports_non_uniform_stroke_as_reduced_render_fidelity() -> Result<(), Box<dyn std::error::Error>>
{
    let content = "q 3 0 0 1 0 0 cm 1 w 10 10 m 50 10 l S Q";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let document = PdfDocument::open(&source)?.to_document()?;

    assert!(
        document
            .warnings
            .iter()
            .any(|warning| warning.code == "PDF_NON_UNIFORM_STROKE_VISUAL")
    );
    let capabilities = docsight_core::document_capabilities(&document);
    assert_eq!(
        capabilities.render,
        docsight_core::CoverageStatus::Approximated
    );

    let coverage = docsight_core::compute_coverage(&document, &source, None, true, 1.0)?;
    assert_eq!(
        coverage.global.visual.status,
        docsight_core::CoverageStatus::Unsupported
    );
    Ok(())
}

fn build_pdf_with_trailer(objects: &[String], trailer_entries: &str) -> Vec<u8> {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{}\nendobj\n", index + 1, object).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R {trailer_entries} >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

fn page_objects(page_entries: &str, extra: &[String]) -> Vec<String> {
    let content = "BT /F1 12 Tf 20 70 Td (Anchor) Tj ET";
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R {page_entries} >>"
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    objects.extend_from_slice(extra);
    objects
}

#[test]
fn reads_the_document_information_dictionary() -> Result<(), Box<dyn std::error::Error>> {
    let objects = page_objects(
        "",
        &["<< /Title <FEFF00500072006F006A006500740061> /Author (Ada Lovelace) /Subject (Quarterly \\050draft\\051) /Producer (Acrobat 9.0) >>".to_owned()],
    );
    let source = DocumentSource::from_bytes(build_pdf_with_trailer(&objects, "/Info 6 0 R"))?;
    let document = PdfDocument::open(&source)?.to_document()?;

    assert_eq!(document.metadata.title.as_deref(), Some("Projeta"));
    assert_eq!(document.metadata.author.as_deref(), Some("Ada Lovelace"));
    assert_eq!(
        document.metadata.subject.as_deref(),
        Some("Quarterly (draft)")
    );
    assert_eq!(document.metadata.producer.as_deref(), Some("Acrobat 9.0"));
    Ok(())
}

#[test]
fn a_malformed_information_dictionary_leaves_the_document_readable()
-> Result<(), Box<dyn std::error::Error>> {
    let objects = page_objects(
        "",
        &["<< /Producer (Generator) /CreationDate (D:20210426121756)Z) >>".to_owned()],
    );
    let source = DocumentSource::from_bytes(build_pdf_with_trailer(&objects, "/Info 6 0 R"))?;
    let document = PdfDocument::open(&source)?.to_document()?;

    assert_eq!(document.metadata.producer, None);
    assert!(!document.blocks.is_empty());
    let unreadable: Vec<_> = document
        .warnings
        .iter()
        .filter(|warning| warning.code == "PDF_INFO_UNREADABLE")
        .collect();
    assert_eq!(unreadable.len(), 1);
    assert!(unreadable[0].message.contains("expected PDF name"));
    Ok(())
}

#[test]
fn reports_absent_document_information_as_unknown() -> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::from_bytes(sample_pdf())?;
    let document = PdfDocument::open(&source)?.to_document()?;

    assert_eq!(document.metadata.title, None);
    assert_eq!(
        document.metadata.producer, None,
        "an absent Info dictionary must not be reported as if the engine produced the document"
    );
    Ok(())
}

#[test]
fn extracts_uri_link_annotations_with_page_local_geometry() -> Result<(), Box<dyn std::error::Error>>
{
    let objects = page_objects(
        "/Annots [6 0 R]",
        &["<< /Type /Annot /Subtype /Link /Rect [20 60 120 80] /A << /S /URI /URI (https://docsight.dev) >> >>".to_owned()],
    );
    let source = DocumentSource::from_bytes(build_pdf_with_trailer(&objects, ""))?;
    let document = PdfDocument::open(&source)?.to_document()?;

    assert_eq!(document.links.len(), 1);
    let link = &document.links[0];
    assert_eq!(link.target, "https://docsight.dev");
    assert!(link.is_external);
    assert_eq!(link.page, Some(1));
    assert!(link.id.as_str().starts_with("lnk_"));
    Ok(())
}

#[test]
fn records_internal_destinations_as_non_external_links() -> Result<(), Box<dyn std::error::Error>> {
    let objects = page_objects(
        "/Annots [6 0 R]",
        &["<< /Type /Annot /Subtype /Link /Rect [20 60 120 80] /Dest /Chapter1 >>".to_owned()],
    );
    let source = DocumentSource::from_bytes(build_pdf_with_trailer(&objects, ""))?;
    let document = PdfDocument::open(&source)?.to_document()?;

    assert_eq!(document.links.len(), 1);
    assert_eq!(document.links[0].target, "Chapter1");
    assert!(!document.links[0].is_external);
    Ok(())
}

#[test]
fn exposes_non_link_annotations_as_page_overlays() -> Result<(), Box<dyn std::error::Error>> {
    let objects = page_objects(
        "/Annots [6 0 R]",
        &[
            "<< /Type /Annot /Subtype /Text /Rect [10 20 30 40] /Contents (Needs review) >>"
                .to_owned(),
        ],
    );
    let source = DocumentSource::from_bytes(build_pdf_with_trailer(&objects, ""))?;
    let document = PdfDocument::open(&source)?.to_document()?;

    assert!(document.links.is_empty());
    let overlay = document.pages[0]
        .overlays
        .first()
        .ok_or("annotation overlay missing")?;
    assert_eq!(overlay.text, "Needs review");
    assert_eq!(overlay.page, 1);
    let bbox = overlay.bbox.ok_or("annotation geometry missing")?;
    assert_eq!(bbox.x0, 10.0);
    assert_eq!(bbox.y0, 60.0);
    assert_eq!(bbox.x1, 30.0);
    assert_eq!(bbox.y1, 80.0);
    Ok(())
}

#[test]
fn rejects_annotations_that_are_not_dictionaries() -> Result<(), Box<dyn std::error::Error>> {
    let objects = page_objects("/Annots [6 0 R]", &["[1 2 3]".to_owned()]);
    let source = DocumentSource::from_bytes(build_pdf_with_trailer(&objects, ""))?;
    let error = PdfDocument::open(&source)?.to_document();

    assert!(matches!(
        error,
        Err(DocsightError::MalformedDocument { .. })
            | Err(DocsightError::MalformedDocumentAt { .. })
    ));
    Ok(())
}

#[test]
fn normalizes_page_boxes_given_by_opposite_corners() -> Result<(), Box<dyn std::error::Error>> {
    let content = "BT /F1 12 Tf 20 70 Td (Corner) Tj ET";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 100 200 0]", ""))?;
    let document = PdfDocument::open(&source)?.to_document()?;

    let page = document.pages.first().ok_or("no page")?;
    assert_eq!(page.width_pt, 200.0);
    assert_eq!(page.height_pt, 100.0);
    assert!(!document.blocks.is_empty());
    Ok(())
}

#[test]
fn rejects_page_boxes_without_area() -> Result<(), Box<dyn std::error::Error>> {
    let content = "BT /F1 12 Tf 20 70 Td (Flat) Tj ET";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 0]", ""))?;

    assert!(matches!(
        PdfDocument::open(&source),
        Err(DocsightError::MalformedDocument { .. })
            | Err(DocsightError::MalformedDocumentAt { .. })
    ));
    Ok(())
}

fn form_xobject_objects(form_content: &str, page_content: &str) -> Vec<String> {
    vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> /XObject << /Fm0 6 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{page_content}\nendstream",
            page_content.len()
        ),
        format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 200 100] /Matrix [1 0 0 1 0 20] /Resources << /Font << /F1 4 0 R >> >> /Length {} >>\nstream\n{form_content}\nendstream",
            form_content.len()
        ),
    ]
}

#[test]
fn extracts_text_from_inside_a_form_xobject() -> Result<(), Box<dyn std::error::Error>> {
    let objects = form_xobject_objects(
        "BT /F1 12 Tf 10 10 Td (Inside form) Tj ET",
        "BT /F1 12 Tf 20 70 Td (On page) Tj ET q 1 0 0 1 0 0 cm /Fm0 Do Q",
    );
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let page = PdfDocument::open(&source)?.page(1)?;

    let text: String = page.spans.iter().map(|span| span.text.as_str()).collect();
    assert!(text.contains("On page"), "page text missing: {text}");
    assert!(text.contains("Inside form"), "form text missing: {text}");
    Ok(())
}

#[test]
fn applies_the_form_matrix_to_nested_geometry() -> Result<(), Box<dyn std::error::Error>> {
    let nested_text = "BT /F1 12 Tf 10 10 Td (Inside form) Tj ET";
    let translated = form_xobject_objects(nested_text, "q /Fm0 Do Q");
    let mut identity = form_xobject_objects(nested_text, "q /Fm0 Do Q");
    identity[5] = identity[5].replace("/Matrix [1 0 0 1 0 20] ", "");

    let translated_span = form_span(&translated, "Inside form")?;
    let identity_span = form_span(&identity, "Inside form")?;

    assert!(
        (identity_span.bbox.y0 - translated_span.bbox.y0 - 20.0).abs() < 0.01,
        "the 20pt form Matrix translation was not applied: {:?} vs {:?}",
        translated_span.bbox,
        identity_span.bbox
    );
    assert!((identity_span.bbox.x0 - translated_span.bbox.x0).abs() < 0.01);
    Ok(())
}

fn form_span(
    objects: &[String],
    needle: &str,
) -> Result<docsight_pdf::PdfTextSpan, Box<dyn std::error::Error>> {
    let source = DocumentSource::from_bytes(build_pdf_with_objects(objects))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    page.spans
        .into_iter()
        .find(|span| span.text.contains(needle))
        .ok_or_else(|| "form span missing".into())
}

#[test]
fn rejects_cycles_between_form_xobjects() -> Result<(), Box<dyn std::error::Error>> {
    let form = "q /Fm0 Do Q";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /XObject << /Fm0 5 0 R >> >> /Contents 4 0 R >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{form}\nendstream", form.len()),
        format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 200 100] /Resources << /XObject << /Fm0 5 0 R >> >> /Length {} >>\nstream\n{form}\nendstream",
            form.len()
        ),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?;

    assert!(matches!(
        document.to_document(),
        Err(DocsightError::MalformedDocument { .. })
            | Err(DocsightError::MalformedDocumentAt { .. })
            | Err(DocsightError::ResourceLimit { .. })
    ));
    Ok(())
}

fn inherited_form_objects(form_resources: &str, form_content: &str) -> Vec<String> {
    let page_content = "BT /F1 12 Tf 20 70 Td (On page) Tj ET q /Fm0 Do Q";
    vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> /XObject << /Fm0 6 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{page_content}\nendstream",
            page_content.len()
        ),
        format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 200 100] {form_resources}/Length {} >>\nstream\n{form_content}\nendstream",
            form_content.len()
        ),
    ]
}

#[test]
fn a_form_that_inherits_resources_listing_itself_is_not_a_cycle()
-> Result<(), Box<dyn std::error::Error>> {
    let objects = inherited_form_objects("", "BT /F1 12 Tf 10 10 Td (Inherited font) Tj ET");
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?;
    let text: String = document
        .page(1)?
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect();
    assert!(text.contains("On page"), "page text missing: {text}");
    assert!(text.contains("Inherited font"), "form text missing: {text}");
    assert!(document.to_document().is_ok());
    Ok(())
}

#[test]
fn a_form_that_lists_but_never_invokes_an_ancestor_is_not_a_cycle()
-> Result<(), Box<dyn std::error::Error>> {
    let objects = inherited_form_objects(
        "/Resources << /Font << /F1 4 0 R >> /XObject << /Fm0 6 0 R >> >> ",
        "BT /F1 12 Tf 10 10 Td (Listed only) Tj ET",
    );
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?;
    assert!(document.to_document().is_ok());
    Ok(())
}

#[test]
fn image_xobject_inside_max_depth_form_renders_without_nesting_error()
-> Result<(), Box<dyn std::error::Error>> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /XObject << /Fm0 4 0 R >> >> /Contents 17 0 R >>".to_owned(),
    ];
    for depth in 0..12_usize {
        let obj_num = 4 + depth;
        let next_ref = obj_num + 1;
        let body = if depth == 11 {
            "q 50 0 0 50 10 10 cm /Im0 Do Q"
        } else {
            "q /Fm0 Do Q"
        };
        let resource_entry = if depth == 11 {
            format!("/Im0 {next_ref} 0 R")
        } else {
            format!("/Fm0 {next_ref} 0 R")
        };
        objects.push(format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources << /XObject << {resource_entry} >> >> /Length {} >>\nstream\n{body}\nendstream",
            body.len()
        ));
    }
    objects.push(
        "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length 3 >>\nstream\n\0\0\0\nendstream".to_owned(),
    );
    let page_content = "q /Fm0 Do Q";
    objects.push(format!(
        "<< /Length {} >>\nstream\n{page_content}\nendstream",
        page_content.len()
    ));
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let raster = PdfDocument::open(&source)?.rasterize(1, 72, None)?;
    assert!(raster.pixels.contains(&0));
    Ok(())
}

#[test]
fn cyclic_form_at_max_depth_reports_malformed_cycle_not_nesting_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /XObject << /Fm0 4 0 R >> >> /Contents 16 0 R >>".to_owned(),
    ];
    for depth in 0..12_usize {
        let obj_num = 4 + depth;
        let next_ref = if depth == 11 { obj_num } else { obj_num + 1 };
        let body = "q /Fm0 Do Q";
        objects.push(format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 100 100] /Resources << /XObject << /Fm0 {next_ref} 0 R >> >> /Length {} >>\nstream\n{body}\nendstream",
            body.len()
        ));
    }
    let page_content = "q /Fm0 Do Q";
    objects.push(format!(
        "<< /Length {} >>\nstream\n{page_content}\nendstream",
        page_content.len()
    ));
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let error = PdfDocument::open(&source)?.page(1).err();
    assert!(
        matches!(
            error,
            Some(DocsightError::MalformedDocument { ref message })
                | Some(DocsightError::MalformedDocumentAt { ref message, .. })
                if message.contains("cycle")
        ),
        "expected cycle error at max depth, got {error:?}"
    );
    Ok(())
}

#[test]
fn a_form_that_invokes_itself_through_inherited_resources_is_a_cycle()
-> Result<(), Box<dyn std::error::Error>> {
    let objects = inherited_form_objects("", "q /Fm0 Do Q");
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?;
    let error = match document.to_document() {
        Err(error) => error,
        Ok(_) => return Err("a self-invoking form must be rejected".into()),
    };
    assert!(
        matches!(
            error,
            DocsightError::MalformedDocument { .. } | DocsightError::MalformedDocumentAt { .. }
        ),
        "{error:?}"
    );
    assert!(
        error
            .to_string()
            .contains("cycle detected between PDF form XObjects")
    );
    Ok(())
}

#[test]
fn reads_a_pdf_whose_header_follows_leading_whitespace() -> Result<(), Box<dyn std::error::Error>> {
    let objects = form_xobject_objects(
        "BT /F1 12 Tf 10 10 Td (Inside form) Tj ET",
        "BT /F1 12 Tf 20 70 Td (Offset header) Tj ET",
    );
    let plain = build_pdf_with_objects(&objects);
    let mut prefixed = b"\n\0 ".to_vec();
    prefixed.extend_from_slice(&plain);

    let source = DocumentSource::from_bytes(prefixed)?;
    let document = PdfDocument::open(&source)?.to_document()?;
    let text: String = document.blocks.iter().map(|block| block.text()).collect();
    assert!(text.contains("Offset header"), "text missing: {text}");
    let offsets: Vec<_> = document
        .warnings
        .iter()
        .filter(|warning| warning.code == "PDF_HEADER_OFFSET")
        .collect();
    assert_eq!(offsets.len(), 1);
    assert!(offsets[0].message.contains("3 leading"));

    let unprefixed = DocumentSource::from_bytes(plain)?;
    let document = PdfDocument::open(&unprefixed)?.to_document()?;
    assert!(
        document
            .warnings
            .iter()
            .all(|warning| warning.code != "PDF_HEADER_OFFSET")
    );
    Ok(())
}

fn invalid_font_program_objects(
    font: &str,
    extra_font_entries: &str,
    program: &str,
) -> Vec<String> {
    let content = "BT /F1 12 Tf 20 70 Td (Readable text) Tj ET";
    vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        format!("<< /Type /Font /Subtype {font} /BaseFont /Embedded-Regular /FontDescriptor 6 0 R {extra_font_entries}>>"),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        "<< /Type /FontDescriptor /FontName /Embedded-Regular /Flags 32 /FontFile2 7 0 R >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{program}\nendstream", program.len()),
    ]
}

#[test]
fn an_invalid_embedded_font_program_is_not_silently_discarded()
-> Result<(), Box<dyn std::error::Error>> {
    let program = "OTTO\u{0}\u{1}\u{0}\u{0}padding bytes for a CFF flavoured OpenType program";
    let objects = invalid_font_program_objects("/TrueType", "/Encoding /WinAnsiEncoding ", program);
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    assert!(matches!(
        PdfDocument::open(&source)?.to_document(),
        Err(DocsightError::MalformedDocument { .. })
    ));
    Ok(())
}

#[test]
fn text_that_depends_on_an_unsupported_font_program_still_fails_closed()
-> Result<(), Box<dyn std::error::Error>> {
    let program = "WOFF\u{0}\u{1}\u{0}\u{0}unsupported web font container bytes";
    let objects = invalid_font_program_objects("/TrueType", "", program);
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    assert!(matches!(
        PdfDocument::open(&source)?.to_document(),
        Err(DocsightError::UnsupportedFeature { .. })
    ));
    Ok(())
}

#[test]
fn shading_operators_reduce_visual_fidelity_without_vetoing_text()
-> Result<(), Box<dyn std::error::Error>> {
    let content = "BT /F1 12 Tf 20 70 Td (Readable) Tj ET q /Sh0 sh Q";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> /Shading << /Sh0 6 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 200 100] >>".to_owned(),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?.to_document()?;

    assert!(
        document
            .blocks
            .iter()
            .any(|block| block.text().contains("Readable")),
        "a shading resource must not veto text extraction"
    );
    assert!(
        document
            .warnings
            .iter()
            .any(|warning| warning.code == "PDF_SHADING_UNSUPPORTED"),
        "the unsupported shading must still be reported"
    );
    assert_eq!(
        docsight_core::document_capabilities(&document).render,
        docsight_core::CoverageStatus::Approximated
    );
    Ok(())
}

#[test]
fn marked_content_points_are_inert() -> Result<(), Box<dyn std::error::Error>> {
    let content = "/Span MP BT /F1 12 Tf 20 70 Td (Marked) Tj ET /Span << /MCID 0 >> DP";
    let source = DocumentSource::from_bytes(build_pdf(content, "[0 0 200 100]", ""))?;
    let page = PdfDocument::open(&source)?.page(1)?;

    assert_eq!(page.spans.len(), 1);
    assert_eq!(page.spans[0].text, "Marked");
    Ok(())
}

#[test]
fn reports_a_scanned_page_as_having_no_text_layer() -> Result<(), Box<dyn std::error::Error>> {
    let content = "q 200 0 0 100 0 0 cm /Im0 Do Q";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /XObject << /Im0 5 0 R >> >> /Contents 4 0 R >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        "<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8 /Length 4 >>\nstream\n\x00\x00\x00\x00\nendstream".to_owned(),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?.to_document()?;

    let warning = document
        .warnings
        .iter()
        .find(|warning| warning.code == "PDF_PAGE_HAS_NO_TEXT_LAYER")
        .ok_or("scanned-page diagnostic missing")?;
    assert!(warning.effect.contains("OCR"));
    Ok(())
}

#[test]
fn reconstructs_kerned_text_without_table_fragmentation() -> Result<(), Box<dyn std::error::Error>>
{
    let content = "BT /F1 10 Tf 20 70 Td [(HABILID) 15 (ADES)] TJ ET";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    assert_eq!(document.tables().count(), 0);
    let text: String = document.blocks.iter().map(|block| block.text()).collect();
    assert!(
        text.contains("HABILIDADES"),
        "expected merged word, got: {text}"
    );
    Ok(())
}

#[test]
fn form_text_has_distinct_semantic_ids_and_unused_resources_are_not_invoked()
-> Result<(), Box<dyn std::error::Error>> {
    let page_content = "/Fm Do";
    let form_content = "BT /F1 10 Tf 20 170 Td (Sample) Tj 0 -50 Td (Sample) Tj ET";
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << /Font << /F1 4 0 R >> /XObject << /Fm 6 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{page_content}\nendstream",page_content.len()),
        format!("<< /Type /XObject /Subtype /Form /BBox [0 0 200 200] /Resources << /Font << /F1 4 0 R >> /XObject << /Unused 7 0 R >> >> /Length {} >>\nstream\n{form_content}\nendstream",form_content.len()),
    ];
    for number in 7..=21 {
        objects.push(format!("<< /Type /XObject /Subtype /Form /BBox [0 0 200 200] /Resources << /XObject << /Unused {} 0 R >> >> /Length 0 >>\nstream\n\nendstream",number+1));
    }
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let first = PdfDocument::open(&source)?.to_document()?;
    let second = PdfDocument::open(&source)?.to_document()?;
    let blocks: Vec<_> = first
        .blocks
        .iter()
        .filter(|block| block.text() == "Sample")
        .collect();
    assert_eq!(blocks.len(), 2);
    assert_ne!(blocks[0].id, blocks[1].id);
    assert!(docsight_core::canonical_violations(&first).is_empty());
    assert_eq!(first, second);
    Ok(())
}

#[test]
fn reconstructs_titles_and_multiword_cells_without_word_columns()
-> Result<(), Box<dyn std::error::Error>> {
    let content = "BT /F1 20 Tf 150 270 Td (Local) Tj 55 0 Td (Guide) Tj ET \
        BT /F1 12 Tf 100 248 Td (A) Tj 11 0 Td (practical) Tj 59 0 Td (reference) Tj ET \
        BT /F1 12 Tf 30 190 Td (Site name) Tj 130 0 Td (Amount) Tj ET \
        BT /F1 12 Tf 30 170 Td (North) Tj 35 0 Td (building) Tj ET \
        BT /F1 12 Tf 190 170 Td (1) Tj ET \
        BT /F1 12 Tf 30 150 Td (South) Tj 35 0 Td (building) Tj ET \
        BT /F1 12 Tf 166 150 Td (12000) Tj ET";
    let source = DocumentSource::from_bytes(build_outline_pdf(content, "[0 0 400 300]"))?;
    let pdf = PdfDocument::open(&source)?;
    let document = pdf.to_document()?;
    assert!(docsight_core::canonical_violations(&document).is_empty());
    let tables = document.tables().collect::<Vec<_>>();
    assert_eq!(tables.len(), 1);
    let (_, table) = tables[0];
    assert_eq!((table.rows, table.columns, table.header_rows), (3, 2, 1));
    assert_eq!(table.detector.as_deref(), Some("alignment-v2"));
    assert_eq!(table.cells[2].text, "North building");
    assert_eq!(table.cells[5].text, "12000");
    let text = document
        .blocks
        .iter()
        .map(|block| block.text())
        .collect::<Vec<_>>()
        .join("\n");
    for expected in [
        "Local Guide",
        "A practical reference",
        "North building",
        "South building",
        "12000",
    ] {
        assert_eq!(text.matches(expected).count(), 1, "{expected}: {text}");
    }
    let repeated = PdfDocument::open(&source)?.to_document()?;
    assert_eq!(document, repeated);
    assert_eq!(
        pdf.rasterize(1, 72, None)?.png,
        pdf.rasterize(1, 72, None)?.png
    );
    Ok(())
}

#[test]
fn identical_catalog_and_trailer_entries_are_diagnosed_without_blocking_reading()
-> Result<(), Box<dyn std::error::Error>> {
    let bytes = build_outline_pdf(
        "BT /F1 12 Tf 20 70 Td (Generic reading sample) Tj ET",
        "[0 0 300 100]",
    );
    let mut bytes = bytes;
    let trailer = bytes
        .windows(7)
        .rposition(|window| window == b"trailer")
        .ok_or("trailer missing")?;
    let suffix = String::from_utf8(bytes.split_off(trailer))?
        .replace("/Root 1 0 R", "/Root 1 0 R /Root 1 0 R");
    bytes.extend_from_slice(suffix.as_bytes());
    let source = DocumentSource::from_bytes(bytes)?;
    let pdf = PdfDocument::open(&source)?;
    let first = pdf.to_document()?;
    assert_eq!(first.pages.len(), 1);
    assert!(
        first
            .blocks
            .iter()
            .any(|block| block.text().contains("Generic reading sample"))
    );
    assert_eq!(
        first
            .warnings
            .iter()
            .filter(|warning| warning.code == "PDF_DICTIONARY_DUPLICATE_NORMALIZED")
            .count(),
        1
    );
    assert_eq!(first, pdf.to_document()?);
    let page = pdf.page(1)?;
    assert!(
        page.warnings
            .iter()
            .any(|warning| warning.code == "PDF_DICTIONARY_DUPLICATE_NORMALIZED")
    );
    let raster = pdf.rasterize(1, 72, None)?;
    assert!(
        raster
            .warnings
            .iter()
            .any(|warning| warning.code == "PDF_DICTIONARY_DUPLICATE_NORMALIZED")
    );
    assert!(!raster.png.is_empty());
    Ok(())
}

#[test]
fn conflicting_metadata_dictionary_entries_are_not_downgraded_to_optional_metadata_warnings()
-> Result<(), Box<dyn std::error::Error>> {
    let content = "BT /F1 12 Tf 20 70 Td (Generic sample) Tj ET";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream",content.len()),
        "<< /Title (First) /Title (Second) >>".to_owned(),
    ];
    let mut bytes = build_pdf_with_objects(&objects);
    let trailer = bytes
        .windows(7)
        .rposition(|window| window == b"trailer")
        .ok_or("trailer missing")?;
    let suffix = String::from_utf8(bytes.split_off(trailer))?
        .replace("/Root 1 0 R", "/Root 1 0 R /Info 6 0 R");
    bytes.extend_from_slice(suffix.as_bytes());
    let source = DocumentSource::from_bytes(bytes)?;
    let pdf = PdfDocument::open(&source)?;
    assert!(
        matches!(pdf.to_document(), Err(DocsightError::MalformedDocumentAt { location, .. }) if location.object.as_deref() == Some("6 0 R"))
    );
    Ok(())
}

#[test]
fn identical_catalog_entries_are_normalized_but_transparency_group_conflicts_are_rejected()
-> Result<(), Box<dyn std::error::Error>> {
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /ViewerPreferences << /DisplayDocTitle true >> /ViewerPreferences<</DisplayDocTitle true>> >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 100] /Resources << >> >>".to_owned(),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let document = PdfDocument::open(&source)?.to_document()?;
    let warning = document
        .warnings
        .iter()
        .find(|warning| warning.code == "PDF_DICTIONARY_DUPLICATE_NORMALIZED")
        .ok_or("normalization warning missing")?;
    assert!(warning.message.contains("ViewerPreferences"));
    assert!(warning.message.contains("1 0 R"));
    let mut conflicting = objects;
    conflicting[2] = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 100] /Group << /S /Transparency /I false >> /Group << /S /Transparency /I true >> /Resources << >> >>".to_owned();
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&conflicting))?;
    assert!(
        matches!(PdfDocument::open(&source), Err(DocsightError::MalformedDocumentAt { location, .. }) if location.object.as_deref() == Some("3 0 R"))
    );
    Ok(())
}

#[test]
fn pdf_glyph_coverage_reports_real_unmapped_fraction() -> Result<(), Box<dyn std::error::Error>> {
    let cmap = "begincmap\n1 beginbfchar\n<01> <0041>\nendbfchar\nendcmap";
    let partial_content = "BT /F1 12 Tf 20 70 Td (\\001\\002) Tj ET";
    let partial_objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /TrueType /BaseFont /Example /ToUnicode 6 0 R >>".to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{partial_content}\nendstream",
            partial_content.len()
        ),
        format!("<< /Length {} >>\nstream\n{cmap}\nendstream", cmap.len()),
    ];
    let partial_source = DocumentSource::from_bytes(build_pdf_with_objects(&partial_objects))?;
    let partial_coverage = PdfDocument::open(&partial_source)?.glyph_coverage()?;
    assert!((partial_coverage - 0.5).abs() < 1e-5, "{partial_coverage}");

    let mapped_content = "BT /F1 12 Tf 20 70 Td (\\001\\001) Tj ET";
    let mut mapped_objects = partial_objects;
    mapped_objects[4] = format!(
        "<< /Length {} >>\nstream\n{mapped_content}\nendstream",
        mapped_content.len()
    );
    let mapped_source = DocumentSource::from_bytes(build_pdf_with_objects(&mapped_objects))?;
    assert_eq!(PdfDocument::open(&mapped_source)?.glyph_coverage()?, 1.0);

    let empty_objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << >> >>".to_owned(),
    ];
    let empty_source = DocumentSource::from_bytes(build_pdf_with_objects(&empty_objects))?;
    assert_eq!(PdfDocument::open(&empty_source)?.glyph_coverage()?, 1.0);
    Ok(())
}

#[test]
fn form_xobject_bbox_clips_drawing_commands() -> Result<(), Box<dyn std::error::Error>> {
    let page_content = "q /Fm0 Do Q";
    let form_content = "0 0 0 rg 0 0 80 80 re f";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /XObject << /Fm0 5 0 R >> >> /Contents 4 0 R >>".to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{page_content}\nendstream",
            page_content.len()
        ),
        format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 20 20] /Matrix [1 0 0 1 10 10] /Resources << >> /Length {} >>\nstream\n{form_content}\nendstream",
            form_content.len()
        ),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let raster = PdfDocument::open(&source)?.rasterize(1, 72, None)?;
    let inside = (85 * raster.width_px as usize + 15) * 3;
    let outside = (85 * raster.width_px as usize + 50) * 3;
    assert_eq!(raster.pixels[inside], 0);
    assert_eq!(raster.pixels[outside], 255);

    let mut missing_bbox = objects;
    missing_bbox[4] = format!(
        "<< /Type /XObject /Subtype /Form /Matrix [1 0 0 1 10 10] /Resources << >> /Length {} >>\nstream\n{form_content}\nendstream",
        form_content.len()
    );
    let bad_source = DocumentSource::from_bytes(build_pdf_with_objects(&missing_bbox))?;
    assert!(matches!(
        PdfDocument::open(&bad_source)?.page(1),
        Err(DocsightError::MalformedDocument { .. })
    ));
    Ok(())
}

#[test]
fn tj_adjustment_respects_horizontal_scale_and_rotation() -> Result<(), Box<dyn std::error::Error>>
{
    let scaled_content = "BT /F1 10 Tf 200 Tz 10 50 Td [(A) -1000 (B)] TJ ET";
    let base_content = "BT /F1 10 Tf 200 Tz 10 50 Td (A) Tj ET";
    let make_doc = |content: &str| {
        build_pdf_with_objects(&[
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        ])
    };
    let scaled_page =
        PdfDocument::open(&DocumentSource::from_bytes(make_doc(scaled_content))?)?.page(1)?;
    let base_page =
        PdfDocument::open(&DocumentSource::from_bytes(make_doc(base_content))?)?.page(1)?;
    let a_span = &base_page.spans[0];
    let b_span = &scaled_page.spans[1];
    assert!(
        (b_span.bbox.x0 - a_span.bbox.x1 - 20.0).abs() < 0.05,
        "expected 20pt TJ gap under 200 Tz: a={:?} b={:?}",
        a_span.bbox,
        b_span.bbox
    );

    let rotated_content = "BT /F1 10 Tf 0 1 -1 0 50 20 Tm [(A) -1000 (B)] TJ ET";
    let rotated_page =
        PdfDocument::open(&DocumentSource::from_bytes(make_doc(rotated_content))?)?.page(1)?;
    let ra = &rotated_page.spans[0];
    let rb = &rotated_page.spans[1];
    assert!(
        (rb.bbox.x0 - ra.bbox.x0).abs() < 0.05,
        "rotated TJ must not drift along x: a={:?} b={:?}",
        ra.bbox,
        rb.bbox
    );
    assert!(
        rb.bbox.y1 < ra.bbox.y0,
        "rotated TJ must advance along rotated text axis: a={:?} b={:?}",
        ra.bbox,
        rb.bbox
    );
    Ok(())
}

#[test]
fn crop_box_intersects_media_box_and_rejects_disjoint() -> Result<(), Box<dyn std::error::Error>> {
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /CropBox [50 20 250 120] /Resources << >> >>".to_owned(),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let info = PdfDocument::open(&source)?.info()?;
    assert!((info.pages[0].width_pt - 150.0).abs() < 0.001);
    assert!((info.pages[0].height_pt - 80.0).abs() < 0.001);

    let mut disjoint = objects;
    disjoint[2] = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /CropBox [150 150 200 200] /Resources << >> >>".to_owned();
    let bad_source = DocumentSource::from_bytes(build_pdf_with_objects(&disjoint))?;
    assert!(matches!(
        PdfDocument::open(&bad_source),
        Err(DocsightError::MalformedDocument { .. })
    ));
    Ok(())
}

#[test]
fn inline_dictionary_skips_percent_comments_with_closing_brackets()
-> Result<(), Box<dyn std::error::Error>> {
    let content = "/Tag << % ignored >>\n /Key 1 >> BDC BT /F1 12 Tf 10 20 Td (Ok) Tj ET EMC";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    let source = DocumentSource::from_bytes(build_pdf_with_objects(&objects))?;
    let page = PdfDocument::open(&source)?.page(1)?;
    assert_eq!(page.spans[0].text, "Ok");
    Ok(())
}

#[test]
fn hybrid_xref_stm_sections_exceeding_sixty_four_open_successfully()
-> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = b"%PDF-1.5\n".to_vec();
    let catalog_offset = bytes.len();
    bytes.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let pages_offset = bytes.len();
    bytes.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
    let page_offset = bytes.len();
    bytes.extend_from_slice(
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << >> >>\nendobj\n",
    );
    let mut prev_offset: Option<usize> = None;
    for index in 0..33_u32 {
        let stm_number = 4 + index;
        let stm_offset = bytes.len();
        let entry_bytes = [0_u8, 0, 0, 0, 0, 0];
        bytes.extend_from_slice(
            format!(
                "{stm_number} 0 obj\n<< /Type /XRef /Size {} /W [1 4 1] /Index [0 1] /Length {} >>\nstream\n",
                stm_number + 1,
                entry_bytes.len()
            )
            .as_bytes(),
        );
        bytes.extend_from_slice(&entry_bytes);
        bytes.extend_from_slice(b"\nendstream\nendobj\n");

        let table_offset = bytes.len();
        if index == 0 {
            bytes.extend_from_slice(
                format!(
                    "xref\n0 4\n0000000000 65535 f \n{catalog_offset:010} 00000 n \n{pages_offset:010} 00000 n \n{page_offset:010} 00000 n \n"
                )
                .as_bytes(),
            );
        } else {
            bytes.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n");
        }
        let prev_entry = prev_offset
            .map(|offset| format!(" /Prev {offset}"))
            .unwrap_or_default();
        bytes.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R /XRefStm {stm_offset}{prev_entry} >>\n",
                stm_number + 1
            )
            .as_bytes(),
        );
        prev_offset = Some(table_offset);
    }
    let last_offset = prev_offset.ok_or("missing xref offset")?;
    bytes.extend_from_slice(format!("startxref\n{last_offset}\n%%EOF\n").as_bytes());
    let source = DocumentSource::from_bytes(bytes)?;
    let pdf = PdfDocument::open(&source)?;
    assert_eq!(pdf.page_count(), 1);
    Ok(())
}

fn build_scanned_objstm_pdf(
    page_count: u32,
    img_dim: u32,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    use std::io::Write;
    let pages_per_stm = 10_u32;
    let stm_count = page_count.div_ceil(pages_per_stm);
    let page_base = 10_u32;
    let img_base = page_base + page_count;
    let content_base = img_base + page_count;
    let stm_base = content_base + page_count;
    let xref_id = stm_base + stm_count;
    let total_objects = xref_id + 1;

    let mut bytes = b"%PDF-1.5\n".to_vec();
    let mut entries: Vec<(u8, u64, u16)> = vec![(0, 0, 65535); total_objects as usize];

    let push_obj = |bytes: &mut Vec<u8>, entries: &mut [(u8, u64, u16)], id: u32, body: &[u8]| {
        entries[id as usize] = (1, bytes.len() as u64, 0);
        bytes.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        bytes.extend_from_slice(body);
        bytes.extend_from_slice(b"\nendobj\n");
    };

    push_obj(
        &mut bytes,
        &mut entries,
        1,
        b"<< /Type /Catalog /Pages 2 0 R >>",
    );
    let kids = (0..page_count)
        .map(|i| format!("{} 0 R", page_base + i))
        .collect::<Vec<_>>()
        .join(" ");
    push_obj(
        &mut bytes,
        &mut entries,
        2,
        format!("<< /Type /Pages /Kids [{kids}] /Count {page_count} >>").as_bytes(),
    );

    let pixel_count = (img_dim * img_dim) as usize;
    for i in 0..page_count {
        let r = (i % 256) as u8;
        let g = ((i.saturating_mul(3)) % 256) as u8;
        let b = ((i.saturating_mul(7)) % 256) as u8;
        let mut raw_rgb = Vec::with_capacity(pixel_count * 3);
        for _ in 0..pixel_count {
            raw_rgb.extend_from_slice(&[r, g, b]);
        }
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&raw_rgb)?;
        let compressed = encoder.finish()?;
        let mut img_obj = format!(
            "<< /Type /XObject /Subtype /Image /Width {img_dim} /Height {img_dim} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
            compressed.len()
        )
        .into_bytes();
        img_obj.extend_from_slice(&compressed);
        img_obj.extend_from_slice(b"\nendstream");
        push_obj(&mut bytes, &mut entries, img_base + i, &img_obj);

        let content = format!("q {img_dim} 0 0 {img_dim} 0 0 cm /Im0 Do Q");
        let content_obj = format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        );
        push_obj(
            &mut bytes,
            &mut entries,
            content_base + i,
            content_obj.as_bytes(),
        );
    }

    for stm_idx in 0..stm_count {
        let stm_id = stm_base + stm_idx;
        let start_i = stm_idx * pages_per_stm;
        let end_i = (start_i + pages_per_stm).min(page_count);
        let mut header = String::new();
        let mut body = Vec::new();
        let mut count_in_stm = 0_u32;
        for i in start_i..end_i {
            let page_id = page_base + i;
            let rel_offset = body.len();
            header.push_str(&format!("{page_id} {rel_offset} "));
            let page_dict = format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {img_dim} {img_dim}] /Resources << /XObject << /Im0 {} 0 R >> >> /Contents {} 0 R >>\n",
                img_base + i,
                content_base + i
            );
            body.extend_from_slice(page_dict.as_bytes());
            entries[page_id as usize] = (2, u64::from(stm_id), count_in_stm as u16);
            count_in_stm += 1;
        }
        let first = header.len();
        let mut stm_raw = header.into_bytes();
        stm_raw.extend_from_slice(&body);
        let mut stm_obj = format!(
            "<< /Type /ObjStm /N {count_in_stm} /First {first} /Length {} >>\nstream\n",
            stm_raw.len()
        )
        .into_bytes();
        stm_obj.extend_from_slice(&stm_raw);
        stm_obj.extend_from_slice(b"\nendstream");
        push_obj(&mut bytes, &mut entries, stm_id, &stm_obj);
    }

    let xref_offset = bytes.len();
    entries[xref_id as usize] = (1, xref_offset as u64, 0);
    let mut xref_data = Vec::with_capacity(entries.len() * 7);
    for &(kind, field1, field2) in &entries {
        xref_data.push(kind);
        xref_data.extend_from_slice(&(field1 as u32).to_be_bytes());
        xref_data.extend_from_slice(&field2.to_be_bytes());
    }
    let mut xref_obj = format!(
        "<< /Type /XRef /Size {total_objects} /W [1 4 2] /Root 1 0 R /Length {} >>\nstream\n",
        xref_data.len()
    )
    .into_bytes();
    xref_obj.extend_from_slice(&xref_data);
    xref_obj.extend_from_slice(b"\nendstream");
    bytes.extend_from_slice(format!("{xref_id} 0 obj\n").as_bytes());
    bytes.extend_from_slice(&xref_obj);
    bytes.extend_from_slice(b"\nendobj\n");
    bytes.extend_from_slice(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
    Ok(bytes)
}

#[test]
fn two_hundred_page_scanned_pdf_evicts_lru_caches_and_enforces_budgets()
-> Result<(), Box<dyn std::error::Error>> {
    let page_count = 200_u32;
    let img_dim = 32_u32;
    let pdf_bytes = build_scanned_objstm_pdf(page_count, img_dim)?;
    let source = DocumentSource::from_bytes(pdf_bytes)?;

    let image_cache_cap = 16 * 1024;
    let objstm_cache_cap = 4 * 1024;
    let tight_budget = docsight_core::ResourceBudget {
        image_cache_bytes: Some(image_cache_cap),
        object_stream_cache_bytes: Some(objstm_cache_cap),
        ..docsight_core::ResourceBudget::default()
    };
    let pdf = PdfDocument::open_with_budget(&source, &tight_budget)?;
    let first_ir = pdf.to_document()?;
    assert_eq!(first_ir.pages.len(), page_count as usize);
    let stats_after_ir = pdf.stats();
    assert!(
        stats_after_ir.object_stream_cache_evictions > 0,
        "expected object stream evictions: {stats_after_ir:?}"
    );
    assert!(
        stats_after_ir.object_stream_cache_bytes <= objstm_cache_cap,
        "object stream cache exceeded budget: {stats_after_ir:?}"
    );

    let mut sampled = Vec::new();
    for page in 1..=page_count {
        let rendered = pdf.rasterize_with_output(page, 72, None, false)?;
        assert_eq!(rendered.width_px, img_dim);
        assert_eq!(rendered.height_px, img_dim);
        if matches!(page, 1 | 100 | 200) {
            let idx = page - 1;
            let expected = [
                (idx % 256) as u8,
                ((idx * 3) % 256) as u8,
                ((idx * 7) % 256) as u8,
            ];
            assert_eq!(
                &rendered.pixels[..3],
                &expected,
                "page {page} pixel mismatch"
            );
            sampled.push(rendered.pixels);
        }
        let (img_entries, img_bytes, _) = pdf.image_cache_stats();
        assert!(img_bytes <= image_cache_cap);
        let (_, objstm_bytes, _) = pdf.object_stream_cache_stats();
        assert!(objstm_bytes <= objstm_cache_cap);
        let _ = img_entries;
    }
    let stats_after_render = pdf.stats();
    assert!(
        stats_after_render.image_cache_evictions > 0,
        "expected image cache evictions: {stats_after_render:?}"
    );
    assert!(stats_after_render.image_cache_bytes <= image_cache_cap);

    let second_ir = pdf.to_document()?;
    assert_eq!(first_ir, second_ir);
    assert_eq!(sampled.len(), 3);

    let page_limit_fail = docsight_core::ResourceBudget {
        max_pages: Some(page_count - 1),
        ..docsight_core::ResourceBudget::default()
    };
    assert!(matches!(
        PdfDocument::open_with_budget(&source, &page_limit_fail),
        Err(DocsightError::ResourceLimit { resource, limit })
            if resource == "PDF pages" && limit == u64::from(page_count - 1)
    ));

    let page_limit_exact = docsight_core::ResourceBudget {
        max_pages: Some(page_count),
        ..docsight_core::ResourceBudget::default()
    };
    assert!(PdfDocument::open_with_budget(&source, &page_limit_exact).is_ok());

    let total_objects =
        10_usize + (page_count as usize) * 3 + (page_count as usize).div_ceil(10) + 1;
    let obj_limit_fail = docsight_core::ResourceBudget {
        max_objects: Some(total_objects - 1),
        ..docsight_core::ResourceBudget::default()
    };
    assert!(matches!(
        PdfDocument::open_with_budget(&source, &obj_limit_fail),
        Err(DocsightError::ResourceLimit { .. })
    ));

    let pixel_limit_exact = docsight_core::ResourceBudget {
        max_raster_pixels: Some(u64::from(img_dim * img_dim)),
        ..docsight_core::ResourceBudget::default()
    };
    let pixel_exact_pdf = PdfDocument::open_with_budget(&source, &pixel_limit_exact)?;
    assert!(
        pixel_exact_pdf
            .rasterize_with_output(1, 72, None, false)
            .is_ok()
    );

    let pixel_limit_fail = docsight_core::ResourceBudget {
        max_raster_pixels: Some(u64::from(img_dim * img_dim) - 1),
        ..docsight_core::ResourceBudget::default()
    };
    let pixel_fail_pdf = PdfDocument::open_with_budget(&source, &pixel_limit_fail)?;
    assert!(matches!(
        pixel_fail_pdf.rasterize_with_output(1, 72, None, false),
        Err(DocsightError::ResourceLimit { .. })
    ));
    Ok(())
}
