use std::fs;
use std::process::Command;

#[path = "../../../fixtures/pdf_fixture.rs"]
mod pdf_fixture;

fn docsight() -> Command {
    Command::new(env!("CARGO_BIN_EXE_docsight"))
}

#[test]
fn exposes_pdf_page_spans_as_deterministic_json() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sample.pdf");
    fs::write(&path, pdf_fixture::sample_pdf())?;
    let first = docsight()
        .args(["page", path.to_str().ok_or("invalid path")?, "1", "--json"])
        .output()?;
    let second = docsight()
        .args(["page", path.to_str().ok_or("invalid path")?, "1", "--json"])
        .output()?;
    assert!(first.status.success());
    assert_eq!(first.stdout, second.stdout);
    let value: serde_json::Value = serde_json::from_slice(&first.stdout)?;
    assert_eq!(value["result"]["number"], 1);
    assert_eq!(value["result"]["width_pt"], 200.0);
    assert_eq!(value["result"]["spans"][0]["text"], "Hello DOCSIGHT");
    assert_eq!(value["warnings"][0]["code"], "PDF_FONT_OUTLINE_MISSING");
    Ok(())
}

#[test]
fn renders_page_bbox_and_object_crops() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sample.pdf");
    let full = directory.path().join("full.png");
    let region = directory.path().join("region.png");
    let object = directory.path().join("object.png");
    fs::write(&path, pdf_fixture::sample_pdf_outlined())?;
    let render = docsight()
        .args([
            "render",
            path.to_str().ok_or("invalid path")?,
            "--page",
            "1",
            "--dpi",
            "144",
            "--out",
            full.to_str().ok_or("invalid output path")?,
        ])
        .output()?;
    assert!(render.status.success());
    assert_png_dimensions(&fs::read(&full)?, 400, 200)?;
    let crop = docsight()
        .args([
            "crop",
            path.to_str().ok_or("invalid path")?,
            "--page",
            "1",
            "--bbox",
            "10,10,110,60",
            "--dpi",
            "144",
            "--out",
            region.to_str().ok_or("invalid output path")?,
        ])
        .output()?;
    assert!(crop.status.success());
    assert_png_dimensions(&fs::read(&region)?, 200, 100)?;
    let page = docsight()
        .args(["page", path.to_str().ok_or("invalid path")?, "1", "--json"])
        .output()?;
    let value: serde_json::Value = serde_json::from_slice(&page.stdout)?;
    let span = value["result"]["spans"][0]["id"]
        .as_str()
        .ok_or("span id missing")?;
    let crop = docsight()
        .args([
            "crop",
            path.to_str().ok_or("invalid path")?,
            "--object",
            span,
            "--dpi",
            "144",
            "--out",
            object.to_str().ok_or("invalid output path")?,
        ])
        .output()?;
    assert!(crop.status.success());
    assert!(fs::metadata(object)?.len() > 50);
    Ok(())
}

#[test]
fn cli_renders_a_pdf_contact_sheet() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sample.pdf");
    let output = directory.path().join("contact.png");
    fs::write(&path, pdf_fixture::sample_pdf_outlined())?;
    let result = docsight()
        .args([
            "--agent",
            "contact-sheet",
            path.to_str().ok_or("invalid path")?,
            "--pages",
            "1",
            "--out",
            output.to_str().ok_or("invalid output path")?,
        ])
        .output()?;
    assert!(result.status.success());
    let value: serde_json::Value = serde_json::from_slice(&result.stdout)?;
    assert_eq!(value["result"]["pages"], serde_json::json!([1]));
    assert!(fs::read(&output)?.starts_with(b"\x89PNG\r\n\x1a\n"));
    Ok(())
}

#[test]
fn invalid_crop_contract_returns_usage_error() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sample.pdf");
    let output = directory.path().join("invalid.png");
    fs::write(&path, pdf_fixture::sample_pdf())?;
    let result = docsight()
        .args([
            "--json-errors",
            "crop",
            path.to_str().ok_or("invalid path")?,
            "--page",
            "1",
            "--out",
            output.to_str().ok_or("invalid output path")?,
        ])
        .output()?;
    assert_eq!(result.status.code(), Some(2));
    let error: serde_json::Value = serde_json::from_slice(&result.stderr)?;
    assert_eq!(error["code"], "USAGE");
    assert!(!output.exists());
    Ok(())
}

#[test]
fn agent_pdf_error_exposes_page_object_operator_and_offset()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("malformed-content.pdf");
    let content = "BT /F1 10 Tf 20 Td (Hello) Tj ET";
    fs::write(&path, pdf_fixture::build_pdf(content, "[0 0 200 100]", ""))?;
    let result = docsight()
        .args(["--agent", "page", path.to_str().ok_or("invalid path")?, "1"])
        .output()?;
    assert_eq!(result.status.code(), Some(11));
    assert!(result.stdout.is_empty());
    let envelope: serde_json::Value = serde_json::from_slice(&result.stderr)?;
    assert_eq!(envelope["error"]["code"], "MALFORMED_DOCUMENT");
    assert_eq!(envelope["error"]["location"]["page"], 1);
    assert_eq!(envelope["error"]["location"]["object"], "5 0 R");
    assert_eq!(envelope["error"]["location"]["operator"], "Td");
    assert_eq!(envelope["error"]["location"]["offset"], 16);
    Ok(())
}

#[test]
fn adversarial_jbig2_and_ccitt_fixtures_fail_with_resource_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let fixtures_dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/adversarial");
    for name in [
        "jbig2_oversized_dimensions.pdf",
        "ccitt_oversized_dimensions.pdf",
    ] {
        let fixture = fixtures_dir.join(name);
        let fixture_str = fixture.to_str().ok_or("invalid fixture path")?;
        let output = directory.path().join(format!("{name}.png"));
        let output_str = output.to_str().ok_or("invalid output path")?;

        let render = docsight()
            .args([
                "--agent",
                "render",
                fixture_str,
                "--page",
                "1",
                "--dpi",
                "72",
                "--out",
                output_str,
            ])
            .output()?;
        assert_eq!(render.status.code(), Some(11), "{name}");
        assert!(render.stdout.is_empty(), "{name}");
        let envelope: serde_json::Value = serde_json::from_slice(&render.stderr)?;
        assert_eq!(envelope["error"]["code"], "MALFORMED_DOCUMENT", "{name}");
        assert!(!output.exists(), "{name}");

        let inspect = docsight()
            .args(["--agent", "inspect", fixture_str])
            .output()?;
        if name == "jbig2_oversized_dimensions.pdf" {
            assert_eq!(inspect.status.code(), Some(11), "{name}");
            assert!(inspect.stdout.is_empty(), "{name}");
            let inspect_error: serde_json::Value = serde_json::from_slice(&inspect.stderr)?;
            assert_eq!(
                inspect_error["error"]["code"], "MALFORMED_DOCUMENT",
                "{name}"
            );
            let text = docsight().args(["--agent", "text", fixture_str]).output()?;
            assert_eq!(text.status.code(), Some(11), "{name}");
            assert!(text.stdout.is_empty(), "{name}");
            let text_error: serde_json::Value = serde_json::from_slice(&text.stderr)?;
            assert_eq!(text_error["error"]["code"], "MALFORMED_DOCUMENT", "{name}");
        } else {
            assert!(inspect.status.success(), "{name}");
        }

        let bounded = docsight()
            .env(
                docsight_core::RESOURCE_BUDGET_ENV,
                r#"{"max_raster_pixels": 25000000}"#,
            )
            .args(["--agent", "inspect", fixture_str])
            .output()?;
        assert_eq!(bounded.status.code(), Some(13), "{name} bounded");
        let bounded_error: serde_json::Value = serde_json::from_slice(&bounded.stderr)?;
        assert_eq!(
            bounded_error["error"]["code"], "RESOURCE_LIMIT",
            "{name} bounded"
        );
    }
    Ok(())
}

#[test]
fn adversarial_ascii85_fixtures_enforce_terminator_and_output_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let fixtures_dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/adversarial");
    for name in ["ascii85_missing_terminator.pdf", "ascii85_lone_tilde.pdf"] {
        let fixture = fixtures_dir.join(name);
        let fixture_str = fixture.to_str().ok_or("invalid fixture path")?;
        for command in ["inspect", "text"] {
            let output = docsight()
                .args(["--agent", command, fixture_str])
                .output()?;
            assert_eq!(
                output.status.code(),
                Some(11),
                "{name} {command} stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(output.stdout.is_empty(), "{name} {command}");
            let envelope: serde_json::Value = serde_json::from_slice(&output.stderr)?;
            assert_eq!(
                envelope["error"]["code"], "MALFORMED_DOCUMENT",
                "{name} {command}"
            );
        }
    }

    let bomb = fixtures_dir.join("ascii85_zero_expansion_limit.pdf");
    let bomb_str = bomb.to_str().ok_or("invalid fixture path")?;
    for command in ["inspect", "text"] {
        let output = docsight().args(["--agent", command, bomb_str]).output()?;
        assert_eq!(
            output.status.code(),
            Some(11),
            "{command} stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty(), "{command}");
        let envelope: serde_json::Value = serde_json::from_slice(&output.stderr)?;
        assert_eq!(envelope["error"]["code"], "MALFORMED_DOCUMENT", "{command}");
    }
    Ok(())
}

#[test]
fn inspect_pdf_with_unsupported_operator_fails_closed() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("unsupported_operator.pdf");
    let content = "BT /F1 12 Tf 10 10 Td (Sample) Tj ET 1 2 3 ZZ";
    fs::write(&path, pdf_fixture::build_pdf(content, "[0 0 200 100]", ""))?;
    let output = docsight()
        .args(["--agent", "inspect", path.to_str().ok_or("invalid path")?])
        .output()?;
    assert_eq!(output.status.code(), Some(20));
    assert!(output.stdout.is_empty());
    let envelope: serde_json::Value = serde_json::from_slice(&output.stderr)?;
    assert_eq!(envelope["error"]["code"], "LAYOUT_PARTIAL");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("ZZ"))
    );
    Ok(())
}

fn assert_png_dimensions(
    bytes: &[u8],
    width: u32,
    height: u32,
) -> Result<(), Box<dyn std::error::Error>> {
    if bytes.get(..8) != Some(b"\x89PNG\r\n\x1a\n") {
        return Err("invalid PNG signature".into());
    }
    let width_bytes: [u8; 4] = bytes.get(16..20).ok_or("PNG width missing")?.try_into()?;
    let height_bytes: [u8; 4] = bytes.get(20..24).ok_or("PNG height missing")?.try_into()?;
    assert_eq!(u32::from_be_bytes(width_bytes), width);
    assert_eq!(u32::from_be_bytes(height_bytes), height);
    Ok(())
}
