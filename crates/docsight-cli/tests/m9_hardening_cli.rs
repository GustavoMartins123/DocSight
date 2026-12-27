use docsight_core::DocumentSource;
use docsight_ooxml::parse_docx;
use docsight_pdf::PdfDocument;
use docsight_render::trace::reproduction_fingerprint;
use docsight_worker::{SandboxPolicy, run_in_sandbox_with_env};
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

fn docsight() -> Command {
    Command::new(env!("CARGO_BIN_EXE_docsight"))
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("validation")
        .join(name)
}

fn pseudo_random_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        out.push((state >> 33) as u8);
    }
    out
}

fn package(
    document_xml: &str,
    styles_xml: Option<&str>,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("[Content_Types].xml", options)?;
        zip.write_all(b"<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"xml\" ContentType=\"application/xml\"/></Types>")?;
        zip.start_file("_rels/.rels", options)?;
        zip.write_all(b"<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/></Relationships>")?;
        zip.start_file("word/document.xml", options)?;
        zip.write_all(document_xml.as_bytes())?;
        if let Some(styles) = styles_xml {
            zip.start_file("word/styles.xml", options)?;
            zip.write_all(styles.as_bytes())?;
            zip.start_file("word/_rels/document.xml.rels", options)?;
            zip.write_all(b"<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rIdStyles\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/></Relationships>")?;
        }
        zip.finish()?;
    }
    Ok(cursor.into_inner())
}

fn package_with_traversal(name: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("[Content_Types].xml", options)?;
        zip.write_all(b"<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"xml\" ContentType=\"application/xml\"/></Types>")?;
        zip.start_file("_rels/.rels", options)?;
        zip.write_all(b"<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/></Relationships>")?;
        zip.start_file("word/document.xml", options)?;
        zip.write_all(b"<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p/></w:body></w:document>")?;
        zip.start_file(name, options)?;
        zip.write_all(b"hostile")?;
        zip.finish()?;
    }
    Ok(cursor.into_inner())
}

fn build_pdf(content: &str, media_box: &str) -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox {media_box} /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>"
        ),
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
fn fuzz_opc_container_rejects_arbitrary_garbage() {
    for seed in 1..=20 {
        let bytes = pseudo_random_bytes(seed, 1024);
        if let Ok(source) = DocumentSource::from_bytes(bytes) {
            let res = parse_docx(&source);
            assert!(res.is_err());
        }
    }
}

#[test]
fn fuzz_pdf_syntax_rejects_corrupted_headers_and_garbage() {
    for seed in 100..=120 {
        let mut bytes = b"%PDF-1.7\n".to_vec();
        bytes.extend_from_slice(&pseudo_random_bytes(seed, 2048));
        if let Ok(source) = DocumentSource::from_bytes(bytes) {
            let res = PdfDocument::open(&source);
            assert!(res.is_err());
        }
    }
}

#[test]
fn fuzz_pdf_xref_rejects_corrupted_tables() -> Result<(), Box<dyn std::error::Error>> {
    let bad_xref = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\nxref\n0 1\n0000000000 65535 f \ntrailer\n<< /Root 1 0 R >>\nstartxref\n999999\n%%EOF";
    let source = DocumentSource::from_bytes(bad_xref.to_vec())?;
    let res = PdfDocument::open(&source);
    assert!(res.is_err());
    Ok(())
}

#[test]
fn fuzz_pdf_content_stream_rejects_malformed_operators() -> Result<(), Box<dyn std::error::Error>> {
    let bad_pdf = build_pdf("BT /F1 12 Tf (hello) UNKNOWN_OP ET", "[0 0 200 200]");
    let source = DocumentSource::from_bytes(bad_pdf)?;
    let doc = PdfDocument::open(&source)?;
    let page_res = doc.page(1);
    assert!(page_res.is_err());
    Ok(())
}

#[test]
fn fuzz_styles_cascade_cycle_detection() -> Result<(), Box<dyn std::error::Error>> {
    let doc_xml = "<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p><w:pPr><w:pStyle w:val=\"A\"/></w:pPr><w:r><w:t>Cycle</w:t></w:r></w:p></w:body></w:document>";
    let styles_xml = "<w:styles xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:style w:type=\"paragraph\" w:styleId=\"A\"><w:basedOn w:val=\"B\"/></w:style><w:style w:type=\"paragraph\" w:styleId=\"B\"><w:basedOn w:val=\"A\"/></w:style></w:styles>";
    let bytes = package(doc_xml, Some(styles_xml))?;
    let source = DocumentSource::from_bytes(bytes)?;
    let res = parse_docx(&source);
    assert!(res.is_err());
    Ok(())
}

#[test]
fn fuzz_ooxml_relationships_rejects_path_traversal() -> Result<(), Box<dyn std::error::Error>> {
    let bytes = package_with_traversal("../outside.xml")?;
    let source = DocumentSource::from_bytes(bytes)?;
    let res = parse_docx(&source);
    assert!(res.is_err());
    Ok(())
}

#[test]
fn sandbox_worker_inspect_runs_isolated_process() -> Result<(), Box<dyn std::error::Error>> {
    let doc_path = fixture("sample_headings.docx");
    let doc_str = doc_path.to_str().ok_or("invalid path")?;

    let output = docsight()
        .args(["inspect", doc_str, "--sandbox", "--json"])
        .output()?;
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(value["schema"], "docsight.agent/v2");
    assert_eq!(value["result"]["format"], "docx");
    assert_eq!(value["result"]["pages"], 4);

    Ok(())
}

#[test]
fn docsight_sandbox_child_without_policy_fails_closed() -> Result<(), Box<dyn std::error::Error>> {
    let output = docsight()
        .arg("--help")
        .env(docsight_worker::SANDBOX_CHILD_ENV, "1")
        .env_remove(docsight_worker::SANDBOX_POLICY_ENV)
        .output()?;
    assert_eq!(output.status.code(), Some(30));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("BACKEND_FAILURE"), "{stderr}");
    assert!(
        stderr.contains(docsight_worker::SANDBOX_POLICY_ENV),
        "{stderr}"
    );
    assert!(stderr.contains("missing"), "{stderr}");
    Ok(())
}

#[test]
fn sandbox_worker_failure_maps_to_backend_failure_exit_code_30()
-> Result<(), Box<dyn std::error::Error>> {
    let worker_exe = std::env::current_exe()?;
    let policy = SandboxPolicy::default();
    let res = run_in_sandbox_with_env(
        &worker_exe,
        &policy,
        &[
            "--exact".to_owned(),
            "sandbox_crash_probe_fixture".to_owned(),
            "--ignored".to_owned(),
            "--nocapture".to_owned(),
        ],
        &[(
            docsight_worker::SANDBOX_CHILD_ENV.to_owned(),
            "1".to_owned(),
        )],
    );
    let err = match res {
        Err(err) => err,
        Ok(output) => {
            return Err(format!(
                "expected BACKEND_FAILURE (exit 30), got Ok exit code {}: stderr={}",
                output.exit_code,
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
    };
    assert_eq!(err.exit_code(), 30);

    Ok(())
}

#[test]
#[ignore = "Invoked as a subprocess fixture by sandbox crash test"]
fn sandbox_crash_probe_fixture() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os(docsight_worker::SANDBOX_CHILD_ENV).is_none() {
        return Err("probe fixture must be invoked with DOCSIGHT_SANDBOX_CHILD=1".into());
    }
    docsight_worker::apply_sandbox_limits_if_child()?;
    std::process::abort();
}

#[test]
fn fingerprint_command_matches_specification_contract() -> Result<(), Box<dyn std::error::Error>> {
    let doc_path = fixture("sample_headings.docx");
    let doc_str = doc_path.to_str().ok_or("invalid path")?;

    let output = docsight().args(["fingerprint", doc_str]).output()?;
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout)?;
    assert!(text.contains("file_sha256"));
    assert!(text.contains("engine"));
    assert!(text.contains("ooxml_engine"));
    assert!(text.contains("pdf_engine"));
    assert!(text.contains("raster_engine"));
    assert!(text.contains("fonts"));
    assert!(text.contains("layout_profile"));
    assert!(text.contains("result_fingerprint"));

    let json_out = docsight()
        .args(["fingerprint", doc_str, "--json"])
        .output()?;
    assert!(json_out.status.success());
    let val: serde_json::Value = serde_json::from_slice(&json_out.stdout)?;
    assert_eq!(val["schema"], "docsight.agent/v2");
    let result = &val["result"];
    assert!(!result["file_sha256"].as_str().ok_or("missing")?.is_empty());
    assert!(
        !result["result_fingerprint"]
            .as_str()
            .ok_or("missing")?
            .is_empty()
    );
    let source = DocumentSource::open(&doc_path)?;
    let expected = reproduction_fingerprint(&source)?;
    assert_eq!(result["engine"], expected.engine);
    assert_eq!(result["ooxml_engine"], expected.ooxml_engine);
    assert_eq!(result["pdf_engine"], expected.pdf_engine);
    assert_eq!(result["raster_engine"], expected.raster_engine);
    assert_eq!(result["fonts"], expected.fonts);
    assert_eq!(result["layout_profile"], expected.layout_profile);
    assert_eq!(result["result_fingerprint"], expected.result_fingerprint);

    Ok(())
}

#[test]
fn fuzz_numbering_rejects_broken_definitions() -> Result<(), Box<dyn std::error::Error>> {
    let doc_xml = "<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p><w:pPr><w:numPr><w:numId w:val=\"7\"/><w:ilvl w:val=\"0\"/></w:numPr></w:pPr><w:r><w:t>Item</w:t></w:r></w:p></w:body></w:document>";
    let numbering_xml = "<w:numbering xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:abstractNum w:abstractNumId=\"1\"><w:lvl w:ilvl=\"0\"></w:lvl></w:abstractNum><w:num w:numId=\"7\"><w:abstractNumId w:val=\"1\"/></w:num></w:numbering>";
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut cursor);
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("[Content_Types].xml", options)?;
        zip.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/numbering.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml"/></Types>"#)?;
        zip.start_file("word/document.xml", options)?;
        zip.write_all(doc_xml.as_bytes())?;
        zip.start_file("word/numbering.xml", options)?;
        zip.write_all(numbering_xml.as_bytes())?;
        zip.finish()?;
    }
    let source = DocumentSource::from_bytes(cursor.into_inner())?;
    let doc = parse_docx(&source)?;
    assert!(
        doc.warnings
            .iter()
            .any(|warning| warning.code == "DOCX_NUMBERING_FORMAT_MISSING")
    );
    Ok(())
}

#[test]
fn fuzz_table_grid_rejects_invalid_spans() -> Result<(), Box<dyn std::error::Error>> {
    for span_value in ["0", "abc", "-1", "999999999999999999999999"] {
        let doc_xml = format!(
            "<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:tbl><w:tr><w:tc><w:tcPr><w:gridSpan w:val=\"{span_value}\"/></w:tcPr><w:p/></w:tc></w:tr></w:tbl></w:body></w:document>"
        );
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut cursor);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("[Content_Types].xml", options)?;
            zip.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#)?;
            zip.start_file("word/document.xml", options)?;
            zip.write_all(doc_xml.as_bytes())?;
            zip.finish()?;
        }
        let source = DocumentSource::from_bytes(cursor.into_inner())?;
        let result = parse_docx(&source);
        assert!(result.is_err(), "span {span_value} must be rejected");
    }
    Ok(())
}

#[test]
fn fuzz_layout_paragraph_never_panics_on_random_text() -> Result<(), Box<dyn std::error::Error>> {
    use docsight_layout::layout_docx;
    let mut state = 42_u64;
    let mut next = move || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        (state >> 33) as u8
    };
    for _ in 0..25 {
        let text: String = (0..120)
            .map(|_| {
                let code = 32 + (next() % 95);
                let character = char::from(code);
                if matches!(character, '<' | '>' | '&' | '\'' | '"') {
                    'x'
                } else {
                    character
                }
            })
            .collect();
        let doc_xml = format!(
            "<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p><w:sectPr/></w:body></w:document>"
        );
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut cursor);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("[Content_Types].xml", options)?;
            zip.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#)?;
            zip.start_file("word/document.xml", options)?;
            zip.write_all(doc_xml.as_bytes())?;
            zip.finish()?;
        }
        let source = DocumentSource::from_bytes(cursor.into_inner())?;
        let parsed = parse_docx(&source)?;
        let laid_out = layout_docx(parsed)?;
        assert!(!laid_out.document.pages.is_empty());
    }
    Ok(())
}

#[test]
fn fuzz_pdf_span_cluster_is_deterministic_and_safe() -> Result<(), Box<dyn std::error::Error>> {
    use docsight_tables::{RulingSegment, TextSpanItem, detect_tables};
    let mut state = 7_u64;
    let mut next = move || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        (state >> 33) as u8
    };
    for _ in 0..25 {
        let span_count = (next() as usize % 12) + 1;
        let spans: Vec<TextSpanItem> = (0..span_count)
            .map(|index| TextSpanItem {
                text: format!("cell {index}"),
                bbox: match docsight_core::Rect::new(
                    (next() % 200) as f32,
                    (next() % 200) as f32,
                    ((next() % 200) as f32) + 201.0,
                    ((next() % 200) as f32) + 201.0,
                ) {
                    Ok(rect) => rect,
                    Err(_) => docsight_core::Rect::new(0.0, 0.0, 10.0, 10.0)
                        .unwrap_or_else(|_| unreachable!("static rect is valid")),
                },
                font_size: 10.0,
                bold: false,
            })
            .collect();
        let first = detect_tables(1, &spans, &[], 595.0, 842.0)?;
        let second = detect_tables(1, &spans, &[], 595.0, 842.0)?;
        assert_eq!(first.len(), second.len());
        for (left, right) in first.iter().zip(&second) {
            assert_eq!(left.bbox, right.bbox);
            assert_eq!(left.cells.len(), right.cells.len());
        }
    }
    let rulings = vec![
        RulingSegment {
            x0: 10.0,
            y0: 10.0,
            x1: 200.0,
            y1: 10.4,
        },
        RulingSegment {
            x0: 10.0,
            y0: 40.0,
            x1: 200.0,
            y1: 40.4,
        },
        RulingSegment {
            x0: 10.0,
            y0: 10.0,
            x1: 10.4,
            y1: 40.0,
        },
        RulingSegment {
            x0: 200.0,
            y0: 10.0,
            x1: 200.4,
            y1: 40.4,
        },
    ];
    let tables = detect_tables(
        1,
        &[TextSpanItem {
            text: "only".to_owned(),
            bbox: match docsight_core::Rect::new(20.0, 15.0, 60.0, 35.0) {
                Ok(rect) => rect,
                Err(_) => unreachable!("static rect is valid"),
            },
            font_size: 10.0,
            bold: false,
        }],
        &rulings,
        595.0,
        842.0,
    )?;
    assert!(tables.len() <= 1);
    Ok(())
}

#[test]
fn sandbox_memory_limit_kills_worker_as_backend_failure() -> Result<(), Box<dyn std::error::Error>>
{
    let worker_exe = std::env::current_exe()?;
    let policy = SandboxPolicy {
        max_memory_bytes: Some(256 * 1024 * 1024),
        cpu_timeout_secs: Some(30),
        wall_timeout_secs: Some(120),
        isolated_temp_dir: false,
        max_output_bytes: Some(64 * 1024 * 1024),
    };
    let res = run_in_sandbox_with_env(
        &worker_exe,
        &policy,
        &[
            "--exact".to_owned(),
            "sandbox_memory_hog_probe_fixture".to_owned(),
            "--ignored".to_owned(),
            "--nocapture".to_owned(),
        ],
        &[(
            docsight_worker::SANDBOX_CHILD_ENV.to_owned(),
            "1".to_owned(),
        )],
    );
    match res {
        Err(error) => assert_eq!(error.exit_code(), 30),
        Ok(output) => assert_ne!(
            output.exit_code, 0,
            "the memory hog must not exit successfully under the sandbox limit"
        ),
    }
    Ok(())
}

#[test]
#[ignore = "Invoked as a subprocess fixture by sandbox memory limit test"]
fn sandbox_memory_hog_probe_fixture() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os(docsight_worker::SANDBOX_CHILD_ENV).is_none() {
        return Err("probe fixture must be invoked with DOCSIGHT_SANDBOX_CHILD=1".into());
    }
    docsight_worker::apply_sandbox_limits_if_child()?;
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        buffer.resize(buffer.len().saturating_add(16 * 1024 * 1024), 0xAB);
    }
}

#[test]
fn sandbox_output_limit_drains_worker_without_deadlock() -> Result<(), Box<dyn std::error::Error>> {
    let docsight_exe = std::path::Path::new(env!("CARGO_BIN_EXE_docsight"));
    let directory = tempfile::tempdir()?;
    let doc_path = directory.path().join("large-output.docx");
    let paragraphs = (0..384)
        .map(|index| {
            format!(
                "<w:p><w:r><w:t>block-{index:03} {}</w:t></w:r></w:p>",
                "bounded evidence ".repeat(12)
            )
        })
        .collect::<String>();
    let xml = format!(
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{paragraphs}<w:sectPr><w:pgSz w:w="12240" w:h="15840"/><w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440" w:header="360" w:footer="360"/></w:sectPr></w:body></w:document>"#
    );
    std::fs::write(&doc_path, package(&xml, None)?)?;
    let baseline = Command::new(docsight_exe)
        .arg("text")
        .arg(&doc_path)
        .output()?;
    assert!(baseline.status.success());
    assert!(baseline.stdout.len() > 65_536);
    let policy = SandboxPolicy {
        max_output_bytes: Some(1024),
        ..SandboxPolicy::default()
    };
    let start = Instant::now();
    let result = run_in_sandbox_with_env(
        docsight_exe,
        &policy,
        &["text".to_owned(), doc_path.to_string_lossy().into_owned()],
        &[(
            docsight_worker::SANDBOX_CHILD_ENV.to_owned(),
            "1".to_owned(),
        )],
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "elapsed: {:?}, result: {result:?}",
        start.elapsed()
    );
    assert!(
        matches!(
            &result,
            Err(docsight_core::DocsightError::ResourceLimit { .. })
        ),
        "{result:?}"
    );
    Ok(())
}

#[test]
fn sandbox_runs_every_subcommand_through_isolation() -> Result<(), Box<dyn std::error::Error>> {
    let doc_path = fixture("sample_headings.docx");
    let doc_str = doc_path.to_str().ok_or("invalid path")?;
    for subcommand in [
        vec!["tables", doc_str],
        vec!["outline", doc_str, "--json"],
        vec!["text", doc_str, "--json"],
        vec!["query", doc_str, "heading[level<=2]", "--json"],
        vec!["overview", doc_str, "--json"],
        vec![
            "focus",
            doc_str,
            "h_11ff36836ef204cec23ee89837654132",
            "--json",
        ],
    ] {
        let output = docsight()
            .args({
                let mut args = subcommand.clone();
                args.push("--sandbox");
                args
            })
            .output()?;
        assert!(
            output.status.success(),
            "sandboxed {:?} failed: {}",
            subcommand,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

#[test]
fn max_document_bytes_override_enforces_limit_and_allows_increase()
-> Result<(), Box<dyn std::error::Error>> {
    let doc_path = fixture("sample_headings.docx");
    let doc_str = doc_path.to_str().ok_or("invalid path")?;

    let too_small = docsight()
        .args(["inspect", doc_str, "--max-document-bytes", "100", "--json"])
        .output()?;
    assert_eq!(too_small.status.code(), Some(13));
    let stderr_small = String::from_utf8_lossy(&too_small.stderr);
    assert!(stderr_small.contains("RESOURCE_LIMIT"));

    let large_enough = docsight()
        .args([
            "inspect",
            doc_str,
            "--max-document-bytes",
            "100kb",
            "--json",
        ])
        .output()?;
    assert!(
        large_enough.status.success(),
        "expected success: {}",
        String::from_utf8_lossy(&large_enough.stderr)
    );

    let invalid_format = docsight()
        .args(["inspect", doc_str, "--max-document-bytes", "invalid"])
        .output()?;
    assert_eq!(invalid_format.status.code(), Some(2));

    let zero_budget = docsight()
        .args(["inspect", doc_str, "--max-document-bytes", "0"])
        .output()?;
    assert_eq!(zero_budget.status.code(), Some(2));

    let directory = tempfile::tempdir()?;
    let document_bytes = std::fs::metadata(&doc_path)?.len().to_string();
    let rejected_limit = document_bytes.parse::<u64>()?.saturating_sub(1).to_string();
    let png = directory.path().join("page.png");
    let trace = directory.path().join("page.dstrace");
    let rejected_render = docsight()
        .args([
            "--agent",
            "--max-document-bytes",
            &rejected_limit,
            "render",
            doc_str,
            "--page",
            "1",
            "--out",
            png.to_str().ok_or("PNG path")?,
            "--trace",
            trace.to_str().ok_or("trace path")?,
        ])
        .output()?;
    assert_eq!(rejected_render.status.code(), Some(13));
    assert!(!png.exists());
    assert!(!trace.exists());

    let accepted_render = docsight()
        .args([
            "--agent",
            "--max-document-bytes",
            &document_bytes,
            "render",
            doc_str,
            "--page",
            "1",
            "--out",
            png.to_str().ok_or("PNG path")?,
            "--trace",
            trace.to_str().ok_or("trace path")?,
        ])
        .output()?;
    assert!(accepted_render.status.success());

    let rejected_replay = docsight()
        .args([
            "--agent",
            "--max-document-bytes",
            &rejected_limit,
            "replay",
            trace.to_str().ok_or("trace path")?,
            "--verify",
        ])
        .output()?;
    assert_eq!(rejected_replay.status.code(), Some(13));
    let accepted_replay = docsight()
        .args([
            "--agent",
            "--max-document-bytes",
            &document_bytes,
            "replay",
            trace.to_str().ok_or("trace path")?,
            "--verify",
        ])
        .output()?;
    assert!(accepted_replay.status.success());

    let bundle = directory.path().join("page.dse");
    let accepted_bundle = docsight()
        .args([
            "--agent",
            "--max-document-bytes",
            &document_bytes,
            "bundle",
            doc_str,
            "--page",
            "1",
            "--out",
            bundle.to_str().ok_or("bundle path")?,
        ])
        .output()?;
    assert!(accepted_bundle.status.success());
    let rejected_verify = docsight()
        .args([
            "--agent",
            "--max-document-bytes",
            &rejected_limit,
            "verify",
            bundle.to_str().ok_or("bundle path")?,
        ])
        .output()?;
    assert_eq!(rejected_verify.status.code(), Some(13));

    Ok(())
}

#[test]
fn sandbox_render_overwrites_existing_regular_file() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let source = fixture("sample_render.pdf");
    let output = directory.path().join("page.png");
    std::fs::write(&output, b"previous regular file")?;

    for _ in 0..2 {
        let result = docsight()
            .args([
                "--agent",
                "--sandbox",
                "render",
                source.to_str().ok_or("source path")?,
                "--page",
                "1",
                "--dpi",
                "72",
                "--out",
                output.to_str().ok_or("output path")?,
            ])
            .output()?;
        assert_eq!(
            result.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(result.stderr.is_empty());
        assert!(std::fs::read(&output)?.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
#[test]
fn sandbox_render_rejects_junction_output_parent() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let real_dir = directory.path().join("real");
    let junction = directory.path().join("junction");
    std::fs::create_dir(&real_dir)?;
    let status = Command::new("cmd")
        .args([
            "/c",
            "mklink",
            "/J",
            junction.to_str().ok_or("junction path")?,
            real_dir.to_str().ok_or("real path")?,
        ])
        .status()?;
    assert!(status.success());

    let source = fixture("sample_render.pdf");
    let output = junction.join("page.png");
    let result = docsight()
        .args([
            "--agent",
            "--json-errors",
            "--sandbox",
            "render",
            source.to_str().ok_or("source path")?,
            "--page",
            "1",
            "--dpi",
            "72",
            "--out",
            output.to_str().ok_or("output path")?,
        ])
        .output()?;
    let _ = std::fs::remove_dir(&junction);
    assert_eq!(result.status.code(), Some(2));
    assert!(result.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&result.stderr)?;
    assert_eq!(error["error"]["code"], "USAGE");
    assert!(!real_dir.join("page.png").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn sandbox_render_rejects_symlink_output_and_parent() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;
    let directory = tempfile::tempdir()?;
    let real_dir = directory.path().join("real");
    std::fs::create_dir(&real_dir)?;
    let target = real_dir.join("existing.png");
    std::fs::write(&target, b"keep")?;
    let source = fixture("sample_render.pdf");

    let link_file = directory.path().join("page.png");
    symlink(&target, &link_file)?;
    let result = docsight()
        .args([
            "--agent",
            "--json-errors",
            "--sandbox",
            "render",
            source.to_str().ok_or("source path")?,
            "--page",
            "1",
            "--dpi",
            "72",
            "--out",
            link_file.to_str().ok_or("link path")?,
        ])
        .output()?;
    assert_eq!(result.status.code(), Some(2));
    assert!(result.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&result.stderr)?;
    assert_eq!(error["error"]["code"], "USAGE");
    assert_eq!(std::fs::read(&target)?, b"keep");

    let link_dir = directory.path().join("linked-dir");
    symlink(&real_dir, &link_dir)?;
    let result = docsight()
        .args([
            "--agent",
            "--json-errors",
            "--sandbox",
            "render",
            source.to_str().ok_or("source path")?,
            "--page",
            "1",
            "--dpi",
            "72",
            "--out",
            link_dir.join("page.png").to_str().ok_or("link dir path")?,
        ])
        .output()?;
    assert_eq!(result.status.code(), Some(2));
    assert!(result.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&result.stderr)?;
    assert_eq!(error["error"]["code"], "USAGE");
    assert!(!real_dir.join("page.png").exists());
    Ok(())
}

fn adversarial_fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("adversarial")
        .join(name)
}

#[test]
fn cli_enforces_opc_ratio_path_and_xml_declaration_checks() -> Result<(), Box<dyn std::error::Error>>
{
    let bomb = adversarial_fixture("docx_spoofed_ratio_bomb.docx");
    for subcommand in ["inspect", "text"] {
        let output = docsight()
            .args([
                "--agent",
                "--json-errors",
                subcommand,
                bomb.to_str().ok_or("bomb path")?,
            ])
            .output()?;
        assert_eq!(output.status.code(), Some(13), "{subcommand}");
        assert!(output.stdout.is_empty(), "{subcommand}");
        let err: serde_json::Value = serde_json::from_slice(&output.stderr)?;
        assert_eq!(err["error"]["code"], "RESOURCE_LIMIT", "{subcommand}");
    }

    for name in [
        "docx_case_collision.docx",
        "docx_encoded_traversal.docx",
        "docx_xxe_declaration.docx",
    ] {
        let path = adversarial_fixture(name);
        for subcommand in ["inspect", "text"] {
            let output = docsight()
                .args([
                    "--agent",
                    "--json-errors",
                    subcommand,
                    path.to_str().ok_or("fixture path")?,
                ])
                .output()?;
            assert_eq!(output.status.code(), Some(11), "{name} {subcommand}");
            assert!(output.stdout.is_empty(), "{name} {subcommand}");
            let err: serde_json::Value = serde_json::from_slice(&output.stderr)?;
            assert_eq!(
                err["error"]["code"], "MALFORMED_DOCUMENT",
                "{name} {subcommand}"
            );
        }
    }

    let temp = tempfile::tempdir()?;
    let benign = temp.path().join("comment_decl.docx");
    let doc_xml = "<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><!-- generic note mentioning <!ENTITY sample> and <!DOCTYPE xml> --><w:body><w:p><w:r><w:t>Generic note</w:t></w:r></w:p></w:body></w:document>";
    std::fs::write(&benign, package(doc_xml, None)?)?;
    for subcommand in ["inspect", "text"] {
        let output = docsight()
            .args([
                "--agent",
                "--json-errors",
                subcommand,
                benign.to_str().ok_or("benign path")?,
            ])
            .output()?;
        assert!(
            output.status.success(),
            "{subcommand}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

fn synthetic_font_bytes(family: &str, total_bytes: usize) -> Vec<u8> {
    let mut head = vec![0_u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5f0f_3cf5_u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000_u16.to_be_bytes());
    let mut hhea = vec![0_u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800_i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200_i16).to_be_bytes());
    hhea[34..36].copy_from_slice(&1_u16.to_be_bytes());
    let maxp = vec![0x00, 0x01, 0x00, 0x00, 0x00, 0x01];
    let hmtx = vec![0x01, 0xf4, 0x00, 0x00];
    let encoded: Vec<u8> = family.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let mut name_table = Vec::new();
    name_table.extend_from_slice(&0_u16.to_be_bytes());
    name_table.extend_from_slice(&1_u16.to_be_bytes());
    name_table.extend_from_slice(&18_u16.to_be_bytes());
    name_table.extend_from_slice(&3_u16.to_be_bytes());
    name_table.extend_from_slice(&1_u16.to_be_bytes());
    name_table.extend_from_slice(&0x0409_u16.to_be_bytes());
    name_table.extend_from_slice(&16_u16.to_be_bytes());
    name_table.extend_from_slice(&(encoded.len() as u16).to_be_bytes());
    name_table.extend_from_slice(&0_u16.to_be_bytes());
    name_table.extend_from_slice(&encoded);
    let tables: [([u8; 4], Vec<u8>); 5] = [
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"maxp", maxp),
        (*b"name", name_table),
    ];
    let mut output = Vec::new();
    output.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
    output.extend_from_slice(&(tables.len() as u16).to_be_bytes());
    output.extend_from_slice(&64_u16.to_be_bytes());
    output.extend_from_slice(&2_u16.to_be_bytes());
    output.extend_from_slice(&16_u16.to_be_bytes());
    let mut offset = 12_u32 + (tables.len() as u32) * 16;
    for (tag, data) in &tables {
        output.extend_from_slice(tag);
        output.extend_from_slice(&0_u32.to_be_bytes());
        output.extend_from_slice(&offset.to_be_bytes());
        output.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += data.len() as u32;
        while !offset.is_multiple_of(4) {
            offset += 1;
        }
    }
    for (_, data) in &tables {
        output.extend_from_slice(data);
        while !output.len().is_multiple_of(4) {
            output.push(0);
        }
    }
    output.resize(total_bytes, 0);
    output
}

fn two_page_pdf() -> Vec<u8> {
    let mut bytes = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![0_usize];
    let objects = [
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        "2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>\nendobj\n",
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << >> >>\nendobj\n",
        "4 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << >> >>\nendobj\n",
    ];
    for object in objects {
        offsets.push(bytes.len());
        bytes.extend_from_slice(object.as_bytes());
    }
    let xref_offset = bytes.len();
    bytes.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for offset in &offsets[1..] {
        bytes.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    bytes.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    bytes
}

fn n_page_pdf(page_count: u32) -> Vec<u8> {
    let mut bytes = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![0_usize];
    let kids = (0..page_count)
        .map(|index| format!("{} 0 R", index + 3))
        .collect::<Vec<_>>()
        .join(" ");
    let catalog = "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_owned();
    let pages = format!("2 0 obj\n<< /Type /Pages /Kids [{kids}] /Count {page_count} >>\nendobj\n");
    offsets.push(bytes.len());
    bytes.extend_from_slice(catalog.as_bytes());
    offsets.push(bytes.len());
    bytes.extend_from_slice(pages.as_bytes());
    for index in 0..page_count {
        let obj_num = index + 3;
        offsets.push(bytes.len());
        let obj = format!(
            "{obj_num} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << >> >>\nendobj\n"
        );
        bytes.extend_from_slice(obj.as_bytes());
    }
    let xref_offset = bytes.len();
    bytes.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for offset in &offsets[1..] {
        bytes.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    bytes.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    bytes
}

#[test]
fn cli_resource_budget_flags_and_sandbox_propagation() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let pdf_path = temp.path().join("two_page.pdf");
    std::fs::write(&pdf_path, two_page_pdf())?;
    let pdf_str = pdf_path.to_str().ok_or("pdf path")?;

    let ok_pages = docsight()
        .args(["--agent", "--max-pages", "2", "inspect", pdf_str])
        .output()?;
    assert!(
        ok_pages.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_pages.stderr)
    );

    let fail_pages = docsight()
        .args(["--agent", "--max-pages", "1", "inspect", pdf_str])
        .output()?;
    assert_eq!(fail_pages.status.code(), Some(13));
    assert!(String::from_utf8_lossy(&fail_pages.stderr).contains("RESOURCE_LIMIT"));

    let font_dir = temp.path().join("fonts");
    std::fs::create_dir(&font_dir)?;
    let font_size = 20 * 1024 * 1024;
    std::fs::write(
        font_dir.join("wide.ttf"),
        synthetic_font_bytes("Wide Synthetic", font_size),
    )?;
    let docx_path = fixture("sample_headings.docx");
    let docx_str = docx_path.to_str().ok_or("docx path")?;
    let font_dir_str = font_dir.to_str().ok_or("font dir")?;

    let default_font_ok = docsight()
        .args(["--agent", "--font-dir", font_dir_str, "inspect", docx_str])
        .output()?;
    assert!(
        default_font_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&default_font_ok.stderr)
    );

    let explicit_font_fail = docsight()
        .args([
            "--agent",
            "--font-dir",
            font_dir_str,
            "--max-font-bytes",
            "16777216",
            "inspect",
            docx_str,
        ])
        .output()?;
    assert_eq!(explicit_font_fail.status.code(), Some(13));
    assert!(String::from_utf8_lossy(&explicit_font_fail.stderr).contains("RESOURCE_LIMIT"));

    let below_font_fail = docsight()
        .args([
            "--agent",
            "--font-dir",
            font_dir_str,
            "--max-font-bytes",
            &(font_size - 1).to_string(),
            "inspect",
            docx_str,
        ])
        .output()?;
    assert_eq!(below_font_fail.status.code(), Some(13));

    let expanded_font_ok = docsight()
        .args([
            "--agent",
            "--font-dir",
            font_dir_str,
            "--max-font-bytes",
            "24mb",
            "inspect",
            docx_str,
        ])
        .output()?;
    assert!(
        expanded_font_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&expanded_font_ok.stderr)
    );

    let sandbox_ok = docsight()
        .args([
            "--agent",
            "--sandbox",
            "--max-memory",
            "256mb",
            "--max-cpu-secs",
            "15",
            "--max-wall-secs",
            "45",
            "--max-output-bytes",
            "16mb",
            "--max-pages",
            "2",
            "inspect",
            pdf_str,
        ])
        .output()?;
    assert!(
        sandbox_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&sandbox_ok.stderr)
    );

    let sandbox_page_limit = docsight()
        .args([
            "--agent",
            "--sandbox",
            "--max-pages",
            "1",
            "inspect",
            pdf_str,
        ])
        .output()?;
    assert_eq!(sandbox_page_limit.status.code(), Some(13));
    assert!(String::from_utf8_lossy(&sandbox_page_limit.stderr).contains("RESOURCE_LIMIT"));

    let sandbox_output_limit = docsight()
        .args([
            "--agent",
            "--sandbox",
            "--max-output-bytes",
            "16",
            "inspect",
            pdf_str,
        ])
        .output()?;
    assert_eq!(sandbox_output_limit.status.code(), Some(13));
    assert!(String::from_utf8_lossy(&sandbox_output_limit.stderr).contains("RESOURCE_LIMIT"));

    let zero_mem = docsight()
        .args([
            "--agent",
            "--sandbox",
            "--max-memory",
            "0",
            "inspect",
            pdf_str,
        ])
        .output()?;
    assert_eq!(zero_mem.status.code(), Some(2));

    let corrupt_env = docsight()
        .env(docsight_core::RESOURCE_BUDGET_ENV, "{not-json")
        .args(["--agent", "inspect", pdf_str])
        .output()?;
    assert_eq!(corrupt_env.status.code(), Some(2));

    let many_pdf = temp.path().join("sixty_five_pages.pdf");
    std::fs::write(&many_pdf, n_page_pdf(65))?;
    let many_pdf_str = many_pdf.to_str().ok_or("many pdf path")?;
    let contact_pages = (1..=65)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let contact_out = temp.path().join("sheet.png");
    let contact_out_str = contact_out.to_str().ok_or("sheet path")?;
    let default_sheet = docsight()
        .args([
            "--agent",
            "contact-sheet",
            many_pdf_str,
            "--pages",
            &contact_pages,
            "--out",
            contact_out_str,
        ])
        .output()?;
    assert!(
        default_sheet.status.success(),
        "{}",
        String::from_utf8_lossy(&default_sheet.stderr)
    );
    let default_sheet_json: serde_json::Value = serde_json::from_slice(&default_sheet.stdout)?;
    assert_eq!(
        default_sheet_json["result"]["pages"]
            .as_array()
            .map(Vec::len),
        Some(65)
    );
    assert!(default_sheet_json["result"]["limits"]["max_pages"].is_null());

    let bounded_sheet_fail = docsight()
        .env(
            docsight_core::RESOURCE_BUDGET_ENV,
            r#"{"max_contact_sheet_pages": 64}"#,
        )
        .args([
            "--agent",
            "contact-sheet",
            many_pdf_str,
            "--pages",
            &contact_pages,
            "--out",
            contact_out_str,
        ])
        .output()?;
    assert_eq!(bounded_sheet_fail.status.code(), Some(2));

    let expanded_sheet = docsight()
        .env(
            docsight_core::RESOURCE_BUDGET_ENV,
            r#"{"max_contact_sheet_pages": 100}"#,
        )
        .args([
            "--agent",
            "contact-sheet",
            many_pdf_str,
            "--pages",
            &contact_pages,
            "--out",
            contact_out_str,
        ])
        .output()?;
    assert!(
        expanded_sheet.status.success(),
        "{}",
        String::from_utf8_lossy(&expanded_sheet.stderr)
    );
    Ok(())
}

#[test]
fn adversarial_docx_xxe_in_comment_and_deep_nested_tables_fail_closed()
-> Result<(), Box<dyn std::error::Error>> {
    let xxe_comment = adversarial_fixture("docx_xxe_in_comment.docx");
    for subcommand in ["inspect", "text"] {
        let output = docsight()
            .args([
                "--agent",
                "--json-errors",
                subcommand,
                xxe_comment.to_str().ok_or("xxe comment path")?,
            ])
            .output()?;
        assert_eq!(output.status.code(), Some(11), "{subcommand}");
        assert!(output.stdout.is_empty(), "{subcommand}");
        let err: serde_json::Value = serde_json::from_slice(&output.stderr)?;
        assert_eq!(err["error"]["code"], "MALFORMED_DOCUMENT", "{subcommand}");
    }

    let deep_tables = adversarial_fixture("docx_deep_nested_tables.docx");
    for subcommand in ["inspect", "text"] {
        let output = docsight()
            .args([
                "--agent",
                "--json-errors",
                subcommand,
                deep_tables.to_str().ok_or("deep tables path")?,
            ])
            .output()?;
        assert_eq!(output.status.code(), Some(13), "{subcommand}");
        assert!(output.stdout.is_empty(), "{subcommand}");
        let err: serde_json::Value = serde_json::from_slice(&output.stderr)?;
        assert_eq!(err["error"]["code"], "RESOURCE_LIMIT", "{subcommand}");
    }
    Ok(())
}

#[test]
fn adversarial_pdf_conflicting_keys_and_cycles_fail_closed()
-> Result<(), Box<dyn std::error::Error>> {
    let conflicting = adversarial_fixture("pdf_conflicting_dict_keys.pdf");
    for subcommand in ["inspect", "text"] {
        let output = docsight()
            .args([
                "--agent",
                "--json-errors",
                subcommand,
                conflicting.to_str().ok_or("conflicting pdf path")?,
            ])
            .output()?;
        assert_eq!(output.status.code(), Some(11), "{subcommand}");
        assert!(output.stdout.is_empty(), "{subcommand}");
        let err: serde_json::Value = serde_json::from_slice(&output.stderr)?;
        assert_eq!(err["error"]["code"], "MALFORMED_DOCUMENT", "{subcommand}");
    }

    let temp = tempfile::tempdir()?;
    for (name, expected_fragment) in [
        ("pdf_cyclic_color_space.pdf", "color space"),
        ("pdf_cyclic_pattern.pdf", "pattern"),
        ("pdf_cyclic_smask.pdf", "soft mask"),
    ] {
        let path = adversarial_fixture(name);
        let render_out = temp.path().join(format!("{name}.png"));
        let output = docsight()
            .args([
                "--agent",
                "--json-errors",
                "render",
                path.to_str().ok_or("cyclic pdf path")?,
                "--page",
                "1",
                "--dpi",
                "72",
                "--out",
                render_out.to_str().ok_or("render output path")?,
            ])
            .output()?;
        assert_eq!(
            output.status.code(),
            Some(11),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty(), "{name}");
        assert!(!render_out.exists(), "{name}");
        let err: serde_json::Value = serde_json::from_slice(&output.stderr)?;
        assert_eq!(err["error"]["code"], "MALFORMED_DOCUMENT", "{name}");
        let message = err["error"]["message"]
            .as_str()
            .ok_or("error message")?
            .to_ascii_lowercase();
        assert!(
            message.contains("cycle") && message.contains(expected_fragment),
            "{name}: unexpected message {message}"
        );
    }
    Ok(())
}

#[test]
fn adversarial_mcp_deep_json_request_returns_parse_error() -> Result<(), Box<dyn std::error::Error>>
{
    let request_bytes = std::fs::read(adversarial_fixture("mcp_deep_json_request.json"))?;
    let output_dir = tempfile::tempdir()?;
    let read_root = adversarial_fixture("mcp_deep_json_request.json")
        .parent()
        .ok_or("fixture parent")?
        .canonicalize()?;
    let mut policy = tempfile::NamedTempFile::new()?;
    let config = serde_json::json!({
        "schema": "docsight.mcp-policy/v1",
        "read_roots": [read_root],
        "write_root": output_dir.path(),
        "allowed_tools": ["inspect_document"]
    });
    serde_json::to_writer(policy.as_file_mut(), &config)?;
    policy.flush()?;

    let mut responses = Vec::new();
    for _ in 0..2 {
        let mut child = docsight()
            .args(["mcp", "--policy"])
            .arg(policy.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().ok_or("child stdin")?;
        stdin.write_all(&request_bytes)?;
        if !request_bytes.ends_with(b"\n") {
            stdin.write_all(b"\n")?;
        }
        stdin.flush()?;
        drop(stdin);
        let output = child.wait_with_output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let response: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["error"]["code"], -32700);
        responses.push(output.stdout);
    }
    assert_eq!(responses[0], responses[1]);
    Ok(())
}

#[test]
fn adversarial_diff_ambiguous_lineage_is_explicit_and_deterministic()
-> Result<(), Box<dyn std::error::Error>> {
    let before = adversarial_fixture("diff_ambiguous_lineage_a.docx");
    let after = adversarial_fixture("diff_ambiguous_lineage_b.docx");
    let before_str = before.to_str().ok_or("before path")?;
    let after_str = after.to_str().ok_or("after path")?;

    let first = docsight()
        .args(["diff", before_str, after_str, "--json"])
        .output()?;
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let second = docsight()
        .args(["diff", before_str, after_str, "--json"])
        .output()?;
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(first.stdout, second.stdout);

    let value: serde_json::Value = serde_json::from_slice(&first.stdout)?;
    let semantic = &value["result"]["semantic"];
    assert!(
        semantic["lineage_ambiguous"]
            .as_u64()
            .ok_or("lineage_ambiguous")?
            >= 1,
        "unexpected diff result: {semantic}"
    );
    assert!(
        value["result"]["warnings"]
            .as_array()
            .ok_or("warnings")?
            .iter()
            .any(|warning| warning["code"] == "DIFF_LINEAGE_AMBIGUOUS"),
        "missing DIFF_LINEAGE_AMBIGUOUS warning: {}",
        value["result"]["warnings"]
    );
    Ok(())
}
