use docsight_core::{DocumentSource, OverlayKind};
use std::io::{Cursor, Write};
use std::process::Command;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn docsight() -> Command {
    Command::new(env!("CARGO_BIN_EXE_docsight"))
}

fn build_vml_watermark_docx() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let content_types = r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/header1.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.header+xml"/></Types>"#;
    let root_rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;
    let doc_rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/header" Target="header1.xml"/></Relationships>"#;
    let mut body_paragraphs = String::new();
    for _ in 0..16 {
        body_paragraphs.push_str("<w:p><w:r><w:t> </w:t></w:r></w:p>");
    }
    body_paragraphs.push_str("<w:p><w:r><w:t>Quarterly field survey notes</w:t></w:r></w:p>");
    let document_xml = format!(
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body>{body_paragraphs}<w:sectPr><w:headerReference w:type="default" r:id="rId1"/><w:pgSz w:w="12240" w:h="15840"/><w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440"/></w:sectPr></w:body></w:document>"#
    );
    let header_xml = r#"<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:v="urn:schemas-microsoft-com:vml" xmlns:o="urn:schemas-microsoft-com:office:office"><w:p><w:r><w:pict><v:shape id="PowerPlusWaterMarkObject901" o:spid="_x0000_s2049" style="position:absolute;width:468pt;height:117pt;rotation:315"><v:textpath style="font-family:Calibri;font-size:1pt" string="DRAFT COPY"/></v:shape></w:pict></w:r></w:p></w:hdr>"#;

    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default();
    for (name, content) in [
        ("[Content_Types].xml", content_types),
        ("_rels/.rels", root_rels),
        ("word/_rels/document.xml.rels", doc_rels),
        ("word/document.xml", document_xml.as_str()),
        ("word/header1.xml", header_xml),
    ] {
        writer.start_file(name, options)?;
        writer.write_all(content.as_bytes())?;
    }
    Ok(writer.finish()?.into_inner())
}

fn build_artifact_watermark_pdf() -> Vec<u8> {
    let content = b"\
BT /F1 12 Tf 1 0 0 1 72 600 Tm (Field survey body line) Tj ET\n\
/Artifact << /Subtype /Watermark >> BDC BT /F1 28 Tf 1 0 0 1 72 596 Tm (SAMPLE MARK) Tj ET EMC\n";
    let objects = [
        ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
        ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
        (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_owned(),
            None,
        ),
        (
            format!("<< /Length {} >>", content.len()),
            Some(content.to_vec()),
        ),
        ("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(), None),
    ];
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

#[test]
fn docx_vml_watermark_projects_overlay_and_matches_dql() -> TestResult {
    let bytes = build_vml_watermark_docx()?;
    let source = DocumentSource::from_bytes(bytes.clone())?;
    let parsed = docsight_ooxml::parse_docx(&source)?;
    let laid_out = docsight_layout::layout_docx(parsed.clone())?;
    let laid_out_again = docsight_layout::layout_docx(parsed)?;
    assert_eq!(
        laid_out.document.pages[0].overlays,
        laid_out_again.document.pages[0].overlays
    );

    let wm = laid_out.document.pages[0]
        .overlays
        .iter()
        .find(|o| o.kind == OverlayKind::Watermark)
        .ok_or("expected watermark overlay on DOCX page 1")?;
    assert_eq!(wm.text, "DRAFT COPY");
    assert_eq!(wm.subtype.as_deref(), Some("vml_watermark"));
    assert_eq!(wm.confidence, Some(1.0));
    assert!(wm.bbox.is_some());

    let dir = tempfile::tempdir()?;
    let docx_path = dir.path().join("survey.docx");
    std::fs::write(&docx_path, &bytes)?;
    let path_str = docx_path.to_str().ok_or("invalid temp docx path")?;
    let query_out = docsight()
        .args(["query", path_str, "paragraph overlaps(watermark)", "--json"])
        .output()?;
    assert!(
        query_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&query_out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&query_out.stdout)?;
    let matches = json["result"]["matches"]
        .as_array()
        .ok_or("matches array missing")?;
    assert!(
        matches.iter().any(|m| {
            m["object"]["text_snippet"].as_str() == Some("Quarterly field survey notes")
        })
    );
    Ok(())
}

#[test]
fn pdf_artifact_watermark_matches_dql_overlaps() -> TestResult {
    let bytes = build_artifact_watermark_pdf();
    let dir = tempfile::tempdir()?;
    let pdf_path = dir.path().join("survey.pdf");
    std::fs::write(&pdf_path, &bytes)?;
    let path_str = pdf_path.to_str().ok_or("invalid temp pdf path")?;
    let query_out = docsight()
        .args(["query", path_str, "paragraph overlaps(watermark)", "--json"])
        .output()?;
    assert!(
        query_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&query_out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&query_out.stdout)?;
    let matches = json["result"]["matches"]
        .as_array()
        .ok_or("matches array missing")?;
    assert_eq!(matches.len(), 1);
    assert_eq!(
        matches[0]["object"]["text_snippet"].as_str(),
        Some("Field survey body line")
    );
    Ok(())
}
