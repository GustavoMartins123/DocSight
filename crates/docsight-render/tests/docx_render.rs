use docsight_core::{DocsightError, DocumentSource};
use docsight_ingest::ingest_docx;
use docsight_render::{
    CONTACT_SHEET_MAX_PAGES, ContactSheetRequest, PreparedDocument, RenderRequest, RenderTarget,
    contact_sheet_prepared, render_contact_sheet, render_document,
};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("validation")
        .join(name)
}

fn contact_sheet_golden() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("goldens")
        .join("contact-sheet.sample_features.golden.json")
}

#[test]
fn renders_docx_full_page_and_object_crop_to_png() -> Result<(), Box<dyn std::error::Error>> {
    let path = fixture("sample_headings.docx");
    let source = DocumentSource::open(&path)?;

    let laid_out = ingest_docx(&source)?;
    let first_heading = laid_out
        .document
        .headings()
        .next()
        .ok_or("heading missing")?;
    let heading_id = first_heading.0.id.to_string();

    let page_render = render_document(
        &source,
        &RenderRequest {
            target: RenderTarget::Page { page: 1 },
            dpi: 72,
        },
    )?;
    assert_eq!(page_render.metadata.page, 1);
    assert_eq!(page_render.metadata.width_px, 612);
    assert_eq!(page_render.metadata.height_px, 792);
    assert!(page_render.png().starts_with(b"\x89PNG\r\n\x1a\n"));

    let crop_render = render_document(
        &source,
        &RenderRequest {
            target: RenderTarget::Object { id: heading_id },
            dpi: 72,
        },
    )?;
    assert_eq!(crop_render.metadata.page, 1);
    assert!(crop_render.metadata.width_px > 0);
    assert!(crop_render.metadata.height_px > 0);
    assert!(crop_render.png().starts_with(b"\x89PNG\r\n\x1a\n"));

    let repeat_render = render_document(
        &source,
        &RenderRequest {
            target: RenderTarget::Page { page: 1 },
            dpi: 72,
        },
    )?;
    assert_eq!(page_render.png(), repeat_render.png());
    Ok(())
}

#[test]
fn renders_bounded_contact_sheet_deterministically() -> Result<(), Box<dyn std::error::Error>> {
    let source = DocumentSource::open(fixture("sample_features.docx"))?;
    let request = ContactSheetRequest {
        pages: vec![1],
        dpi: 72,
    };
    let first = render_contact_sheet(&source, &request)?;
    let second = render_contact_sheet(&source, &request)?;
    assert_eq!(first.png(), second.png());
    assert_eq!(first.metadata.pages, vec![1]);
    assert_eq!(first.metadata.labels, vec!["p. 1"]);
    assert_eq!((first.metadata.columns, first.metadata.rows), (1, 1));
    assert_eq!(
        (first.metadata.width_px, first.metadata.height_px),
        (280, 360)
    );
    assert!(first.png().starts_with(b"\x89PNG\r\n\x1a\n"));
    let output_sha256 = Sha256::digest(first.png())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let mut golden: serde_json::Value =
        serde_json::from_slice(&std::fs::read(contact_sheet_golden())?)?;
    if std::env::var("DOCSIGHT_UPDATE_GOLDENS").is_ok_and(|value| value == "1") {
        golden["output_sha256"] = serde_json::json!(output_sha256);
        let mut bytes = serde_json::to_vec_pretty(&golden)?;
        bytes.push(b'\n');
        std::fs::write(contact_sheet_golden(), bytes)?;
    }
    assert_eq!(golden["pages"], serde_json::json!([1]));
    assert_eq!(golden["dpi"], 72);
    assert_eq!(golden["width_px"], 280);
    assert_eq!(golden["height_px"], 360);
    assert_eq!(golden["media_type"], "image/png");
    assert_eq!(golden["output_sha256"], output_sha256);
    assert!(matches!(
        render_contact_sheet(
            &source,
            &ContactSheetRequest {
                pages: vec![2],
                dpi: 72,
            },
        ),
        Err(DocsightError::ObjectNotFound { .. })
    ));
    let tight_budget = docsight_core::ResourceBudget {
        max_contact_sheet_pages: Some(CONTACT_SHEET_MAX_PAGES),
        ..docsight_core::ResourceBudget::default()
    };
    assert!(matches!(
        docsight_render::render_contact_sheet_with_password_and_budget(
            &source,
            &ContactSheetRequest {
                pages: vec![1; CONTACT_SHEET_MAX_PAGES + 1],
                dpi: 72,
            },
            b"",
            &tight_budget,
        ),
        Err(DocsightError::ResourceLimit { .. })
    ));
    Ok(())
}

fn build_three_page_pdf() -> Vec<u8> {
    let content = b"q 0 0 0 rg 10 10 20 20 re f Q".to_vec();
    let objects = [
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        (
            "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 80 80] /Resources << >> /Contents 6 0 R >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 80 80] /Resources << >> /Contents 6 0 R >>".to_owned(),
            None,
        ),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 80 80] /Resources << >> /Contents 6 0 R >>".to_owned(),
            None,
        ),
        (format!("<< /Length {} >>", content.len()), Some(content)),
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (index, (header, stream)) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        match stream {
            Some(bytes) => {
                pdf.extend_from_slice(
                    format!("{} 0 obj\n{header}\nstream\n", index + 1).as_bytes(),
                );
                pdf.extend_from_slice(bytes);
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

#[test]
fn multipage_contact_sheet_encodes_only_final_sheet_png() -> Result<(), Box<dyn std::error::Error>>
{
    let source = DocumentSource::from_bytes(build_three_page_pdf())?;
    let request = ContactSheetRequest {
        pages: vec![1, 2, 3],
        dpi: 72,
    };
    let prepared = PreparedDocument::open(&source, None)?;
    let sheet = contact_sheet_prepared(&prepared, &request)?;
    let stats = prepared.stats();
    assert_eq!(stats.ingest_count, 1);
    assert_eq!(stats.raster_count, 3);
    assert_eq!(stats.page_png_encode_count, 0);
    assert_eq!(stats.png_encode_count, 1);

    let via_source = render_contact_sheet(&source, &request)?;
    assert_eq!(sheet.png(), via_source.png());
    Ok(())
}

fn minimal_docx_bytes(document_xml: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    use std::io::Write;
    let cursor = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(cursor);
    let options = zip::write::SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document_xml.as_bytes())?;
    Ok(writer.finish()?.into_inner())
}

#[test]
fn renders_docx_drawingml_basic_shapes_and_textbox_to_png_svg_and_trace()
-> Result<(), Box<dyn std::error::Error>> {
    let document_xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:wps="http://schemas.microsoft.com/office/word/2010/wordprocessingShape"><w:body><w:p><w:r><w:drawing><wp:inline><wp:extent cx="1828800" cy="0"/><wp:docPr id="1" name="Divider"/><a:graphic><a:graphicData><wps:wsp><wps:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1828800" cy="0"/></a:xfrm><a:prstGeom prst="line"><a:avLst/></a:prstGeom><a:ln w="25400"><a:solidFill><a:srgbClr val="CC0000"/></a:solidFill></a:ln></wps:spPr></wps:wsp></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p><w:p><w:r><w:drawing><wp:inline><wp:extent cx="1828800" cy="762000"/><wp:docPr id="2" name="Note Box"/><a:graphic><a:graphicData><wps:wsp><wps:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1828800" cy="762000"/></a:xfrm><a:prstGeom prst="roundRect"><a:avLst><a:gd name="adj" fmla="val 20000"/></a:avLst></a:prstGeom><a:solidFill><a:srgbClr val="E8F4FA"/></a:solidFill><a:ln w="19050"><a:solidFill><a:srgbClr val="1A5276"/></a:solidFill></a:ln></wps:spPr><wps:txbx><w:txbxContent><w:p><w:r><w:t>Alpha textbox note</w:t></w:r></w:p></w:txbxContent></wps:txbx></wps:wsp></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p><w:p><w:r><w:drawing><wp:inline><wp:extent cx="914400" cy="609600"/><wp:docPr id="3" name="Status Oval"/><a:graphic><a:graphicData><wps:wsp><wps:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="914400" cy="609600"/></a:xfrm><a:prstGeom prst="ellipse"><a:avLst/></a:prstGeom><a:solidFill><a:srgbClr val="2ECC71"/></a:solidFill><a:ln w="12700"><a:solidFill><a:srgbClr val="145A32"/></a:solidFill></a:ln></wps:spPr></wps:wsp></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p><w:sectPr><w:pgSz w:w="6000" w:h="6000"/><w:pgMar w:top="720" w:right="720" w:bottom="720" w:left="720"/></w:sectPr></w:body></w:document>"#;
    let source = DocumentSource::from_bytes(minimal_docx_bytes(document_xml)?)?;
    let prepared = PreparedDocument::open(&source, None)?;
    let request = RenderRequest {
        target: RenderTarget::Page { page: 1 },
        dpi: 72,
    };

    let png_render = docsight_render::render_prepared(
        &prepared,
        &request,
        docsight_render::RenderOutputMode::PngAndPixels,
    )?;
    let decoded = docsight_core::decode_png(png_render.png())?;
    let has_red_line = decoded
        .rgba
        .chunks_exact(4)
        .any(|px| px[0] > 180 && px[1] < 40 && px[2] < 40);
    let has_blue_fill = decoded
        .rgba
        .chunks_exact(4)
        .any(|px| px[0] == 0xe8 && px[1] == 0xf4 && px[2] == 0xfa);
    let has_green_ellipse = decoded
        .rgba
        .chunks_exact(4)
        .any(|px| px[0] == 0x2e && px[1] == 0xcc && px[2] == 0x71);
    assert!(has_red_line, "expected red line pixels in DOCX raster");
    assert!(
        has_blue_fill,
        "expected roundRect fill pixels in DOCX raster"
    );
    assert!(
        has_green_ellipse,
        "expected green ellipse pixels in DOCX raster"
    );

    let (_, _, svg_bytes) = docsight_render::render_prepared_svg_to_writer(
        &prepared,
        &request,
        docsight_render::RenderOverlayOptions::default(),
        Vec::new(),
    )?;
    let svg = String::from_utf8(svg_bytes)?;
    assert!(svg.contains("<line "), "expected <line> in SVG: {svg}");
    assert!(svg.contains("rx="), "expected rounded <rect> in SVG: {svg}");
    assert!(
        svg.contains("<ellipse "),
        "expected <ellipse> in SVG: {svg}"
    );
    assert!(
        svg.contains("Alpha textbox note"),
        "expected textbox text in SVG: {svg}"
    );

    let trace = docsight_render::trace::record_trace_prepared(
        &prepared,
        &request,
        docsight_render::trace::ArtifactLimits::default(),
    )?;
    assert!(
        trace
            .manifest
            .display_list
            .operations
            .iter()
            .any(|op| matches!(
                op,
                docsight_render::trace::TraceDisplayOperation::Stroke { .. }
            ))
    );
    assert!(
        trace
            .manifest
            .display_list
            .operations
            .iter()
            .any(|op| matches!(
                op,
                docsight_render::trace::TraceDisplayOperation::Fill { .. }
            ))
    );
    let verified = docsight_render::trace::verify_trace_prepared(
        &trace,
        &prepared,
        docsight_render::trace::ArtifactLimits::default(),
    )?;
    assert!(verified.valid);
    Ok(())
}
