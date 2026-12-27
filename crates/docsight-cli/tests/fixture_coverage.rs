use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn docsight() -> Command {
    Command::new(env!("CARGO_BIN_EXE_docsight"))
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/validation")
        .join(name)
}

fn run_json(args: &[&str]) -> Result<Value, Box<dyn std::error::Error>> {
    let output = docsight().args(args).output()?;
    assert!(
        output.status.success(),
        "command {:?} failed ({:?}): stderr={} stdout={}",
        args,
        output.status.code(),
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout),
    );
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr for {:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn run_raw(args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    Ok(docsight().args(args).output()?)
}

fn path_str(path: &Path) -> Result<&str, Box<dyn std::error::Error>> {
    Ok(path.to_str().ok_or("non-utf8 path")?)
}

fn assert_deterministic_inspect(path: &Path) -> TestResult {
    let file = path_str(path)?;
    let first = run_raw(&["--agent", "inspect", file])?;
    let second = run_raw(&["--agent", "inspect", file])?;
    assert!(first.status.success());
    assert_eq!(first.stdout, second.stdout);
    assert!(first.stderr.is_empty());
    assert!(second.stderr.is_empty());
    Ok(())
}

#[test]
fn pdf_icc_trc_and_smask_inherited_fixtures_work_end_to_end() -> TestResult {
    let dir = tempdir()?;
    for (name, expected_text) in [
        ("sample_pdf_icc_trc.pdf", "Catalog Color Swatch Summary"),
        (
            "sample_pdf_smask_inherited_cs.pdf",
            "Harbor Inventory Report",
        ),
    ] {
        let doc = fixture(name);
        let file = path_str(&doc)?;
        assert_deterministic_inspect(&doc)?;

        let inspect = run_json(&["--agent", "inspect", file])?;
        assert_eq!(inspect["result"]["format"], "pdf");
        assert_eq!(inspect["result"]["pages"], 1);
        let warnings = inspect["warnings"].as_array().ok_or("warnings missing")?;
        assert!(
            !warnings
                .iter()
                .any(|w| w["code"] == "PDF_ICC_ALTERNATE_USED"
                    || w["code"] == "PDF_SOFT_MASK_IGNORED"),
            "unexpected warnings for {name}: {warnings:?}"
        );

        let text = run_json(&["--agent", "text", file])?;
        assert!(text.to_string().contains(expected_text));

        let overview = run_json(&["--agent", "overview", file])?;
        assert_eq!(overview["schema"], "docsight.agent/v2");

        let coverage = run_json(&["--agent", "coverage", file, "--page", "1", "--regions"])?;
        assert_eq!(
            coverage["result"]["pages"].as_array().map(Vec::len),
            Some(1)
        );

        let png = dir.path().join(format!("{name}.png"));
        let svg = dir.path().join(format!("{name}.svg"));
        let annotated = dir.path().join(format!("{name}.annotated.png"));
        let _ = run_json(&[
            "--agent",
            "render",
            file,
            "--page",
            "1",
            "--dpi",
            "72",
            "--out",
            path_str(&png)?,
        ])?;
        let _ = run_json(&[
            "--agent",
            "render",
            file,
            "--page",
            "1",
            "--dpi",
            "72",
            "--format",
            "svg",
            "--out",
            path_str(&svg)?,
        ])?;
        let _ = run_json(&[
            "--agent",
            "render",
            file,
            "--page",
            "1",
            "--dpi",
            "72",
            "--debug-boxes",
            "--labels",
            "--out",
            path_str(&annotated)?,
        ])?;
        assert!(std::fs::read(&png)?.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(std::fs::read_to_string(&svg)?.contains("<svg"));
        assert!(std::fs::read(&annotated)?.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
    Ok(())
}

#[test]
fn pdf_rotated_cropped_tagged_and_graphics_suite_fixtures_work_end_to_end() -> TestResult {
    let dir = tempdir()?;

    let rotated = fixture("sample_pdf_rotated_cropped.pdf");
    let rotated_s = path_str(&rotated)?;
    assert_deterministic_inspect(&rotated)?;
    let rot_inspect = run_json(&["--agent", "inspect", rotated_s])?;
    assert_eq!(rot_inspect["result"]["pages"], 4);
    let rot_text = run_json(&["--agent", "text", rotated_s])?;
    for phrase in [
        "North Wing Floorplan",
        "East Wing Floorplan",
        "South Wing Floorplan",
        "West Wing Floorplan",
    ] {
        assert!(rot_text.to_string().contains(phrase));
    }
    for page_num in 1..=4 {
        let out = dir.path().join(format!("rot_p{page_num}.png"));
        let _ = run_json(&[
            "--agent",
            "render",
            rotated_s,
            "--page",
            &page_num.to_string(),
            "--dpi",
            "72",
            "--out",
            path_str(&out)?,
        ])?;
        assert!(std::fs::read(&out)?.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    let tagged = fixture("sample_pdf_tagged_structure.pdf");
    let tagged_s = path_str(&tagged)?;
    assert_deterministic_inspect(&tagged)?;
    let tagged_text = run_json(&["--agent", "text", tagged_s])?;
    assert!(tagged_text.to_string().contains("Riverside Bakery Catalog"));
    let tagged_tables = run_json(&["--agent", "tables", tagged_s])?;
    assert!(
        tagged_tables["result"]["tables"]
            .as_array()
            .is_some_and(|tables| !tables.is_empty())
    );
    let tagged_page = run_json(&["--agent", "page", tagged_s, "1"])?;
    let overlays = tagged_page["result"]["overlays"]
        .as_array()
        .ok_or("missing overlays")?;
    assert!(overlays.iter().any(|overlay| {
        overlay["kind"] == "watermark"
            && overlay["text"]
                .as_str()
                .is_some_and(|t| t.contains("INTERNAL DRAFT"))
    }));
    let tagged_find = run_json(&["--agent", "find", tagged_s, "Sourdough"])?;
    assert!(
        tagged_find["result"]["matches"]
            .as_array()
            .is_some_and(|matches| !matches.is_empty())
    );

    let graphics = fixture("sample_pdf_graphics_suite.pdf");
    let graphics_s = path_str(&graphics)?;
    assert_deterministic_inspect(&graphics)?;
    let graphics_text = run_json(&["--agent", "text", graphics_s])?;
    assert!(
        graphics_text
            .to_string()
            .contains("Botanical Garden Print Guide")
    );
    let graphics_png = dir.path().join("graphics.png");
    let _ = run_json(&[
        "--agent",
        "render",
        graphics_s,
        "--page",
        "1",
        "--dpi",
        "72",
        "--out",
        path_str(&graphics_png)?,
    ])?;
    let graphics_svg = dir.path().join("graphics.svg");
    let _ = run_json(&[
        "--agent",
        "render",
        graphics_s,
        "--page",
        "1",
        "--dpi",
        "72",
        "--format",
        "svg",
        "--out",
        path_str(&graphics_svg)?,
    ])?;
    assert!(std::fs::read(&graphics_png)?.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(std::fs::read_to_string(&graphics_svg)?.contains("<svg"));

    let crop_png = dir.path().join("graphics_crop.png");
    let _ = run_json(&[
        "--agent",
        "crop",
        graphics_s,
        "--page",
        "1",
        "--bbox",
        "0,0,200,120",
        "--dpi",
        "72",
        "--out",
        path_str(&crop_png)?,
    ])?;
    assert!(std::fs::read(&crop_png)?.starts_with(b"\x89PNG\r\n\x1a\n"));
    Ok(())
}

#[test]
fn docx_rich_layout_empty_and_sandbox_work_end_to_end() -> TestResult {
    let dir = tempdir()?;
    let rich = fixture("sample_docx_rich_layout.docx");
    let rich_s = path_str(&rich)?;
    assert_deterministic_inspect(&rich)?;

    let inspect = run_json(&["--agent", "inspect", rich_s])?;
    assert_eq!(inspect["result"]["format"], "docx");
    assert!(inspect["result"]["pages"].as_u64().unwrap_or(0) >= 2);
    assert!(inspect["result"]["headings"].as_u64().unwrap_or(0) >= 3);
    assert!(inspect["result"]["tables"].as_u64().unwrap_or(0) >= 2);
    assert_eq!(inspect["result"]["figures"], 1);
    assert_eq!(inspect["result"]["comments"], 1);
    assert_eq!(inspect["result"]["tracked"]["insertions"], 1);
    assert_eq!(inspect["result"]["tracked"]["deletions"], 1);

    let outline = run_json(&["--agent", "outline", rich_s])?;
    assert!(
        outline["result"]["headings"]
            .as_array()
            .is_some_and(|h| h.len() >= 3)
    );
    let first_heading_id = outline["result"]["headings"][0]["id"]
        .as_str()
        .ok_or("missing heading id")?;

    let explain = run_json(&["--agent", "explain", rich_s, first_heading_id, "--layout"])?;
    assert_eq!(explain["schema"], "docsight.agent/v2");

    let query = run_json(&["--agent", "query", rich_s, "heading[level<=2]"])?;
    assert!(
        query["result"]["matches"]
            .as_array()
            .is_some_and(|m| m.len() >= 2)
    );

    let find = run_json(&["--agent", "find", rich_s, "São Paulo"])?;
    assert!(
        find["result"]["matches"]
            .as_array()
            .is_some_and(|m| !m.is_empty())
    );

    let sandbox_text = run_json(&["--agent", "--sandbox", "text", rich_s])?;
    assert!(sandbox_text.to_string().contains("مرحبا بالعالم"));

    let overview = run_json(&["--agent", "overview", rich_s])?;
    assert_eq!(overview["schema"], "docsight.agent/v2");

    let coverage = run_json(&["--agent", "coverage", rich_s, "--regions"])?;
    assert!(
        coverage["result"]["pages"]
            .as_array()
            .is_some_and(|p| p.len() >= 2)
    );

    let page_png = dir.path().join("rich_p1.png");
    let _ = run_json(&[
        "--agent",
        "render",
        rich_s,
        "--page",
        "1",
        "--dpi",
        "72",
        "--out",
        path_str(&page_png)?,
    ])?;
    assert!(std::fs::read(&page_png)?.starts_with(b"\x89PNG\r\n\x1a\n"));

    let bundle = dir.path().join("rich.dse");
    let _ = run_json(&[
        "--agent",
        "bundle",
        rich_s,
        "--object",
        first_heading_id,
        "--dpi",
        "72",
        "--include-crop",
        "--out",
        path_str(&bundle)?,
    ])?;
    let verified = run_json(&["--agent", "verify", path_str(&bundle)?])?;
    assert_eq!(verified["result"]["verification"]["valid"], true);
    assert_eq!(verified["result"]["verification"]["crop_verified"], true);

    for empty_name in ["sample_docx_empty.docx", "sample_pdf_empty_page.pdf"] {
        let empty = fixture(empty_name);
        let empty_s = path_str(&empty)?;
        assert_deterministic_inspect(&empty)?;
        let empty_inspect = run_json(&["--agent", "inspect", empty_s])?;
        assert_eq!(empty_inspect["result"]["pages"], 1);
        let empty_png = dir.path().join(format!("{empty_name}.png"));
        let _ = run_json(&[
            "--agent",
            "render",
            empty_s,
            "--page",
            "1",
            "--dpi",
            "72",
            "--out",
            path_str(&empty_png)?,
        ])?;
        assert!(std::fs::read(&empty_png)?.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
    Ok(())
}

#[test]
fn encrypted_pdf_and_diff_pair_fixtures_work_end_to_end() -> TestResult {
    let dir = tempdir()?;
    let encrypted = fixture("sample_pdf_encrypted_aes.pdf");
    let enc_s = path_str(&encrypted)?;

    let no_pw = run_raw(&["--agent", "inspect", enc_s])?;
    assert_eq!(no_pw.status.code(), Some(12));
    assert!(no_pw.stdout.is_empty());

    let pw_file = dir.path().join("pw.txt");
    let key_file = dir.path().join("cache.key");
    let cache_dir = dir.path().join("cache");
    std::fs::write(&pw_file, b"open-sesame")?;
    std::fs::write(&key_file, b"fixture-cache-passphrase")?;

    let unlocked = run_json(&[
        "--agent",
        "--password-file",
        path_str(&pw_file)?,
        "--cache-dir",
        path_str(&cache_dir)?,
        "--cache-key-file",
        path_str(&key_file)?,
        "text",
        enc_s,
    ])?;
    assert!(unlocked.to_string().contains("Private Orchard Ledger"));

    let unlocked_cached = run_json(&[
        "--agent",
        "--password-file",
        path_str(&pw_file)?,
        "--cache-dir",
        path_str(&cache_dir)?,
        "--cache-key-file",
        path_str(&key_file)?,
        "text",
        enc_s,
    ])?;
    assert_eq!(unlocked, unlocked_cached);

    let v1 = fixture("sample_docx_diff_v1.docx");
    let v2 = fixture("sample_docx_diff_v2.docx");
    let diff_dir = dir.path().join("diff_out");
    let diff = run_json(&[
        "--agent",
        "diff",
        path_str(&v1)?,
        path_str(&v2)?,
        "--visual",
        "--dpi",
        "72",
        "--out-dir",
        path_str(&diff_dir)?,
    ])?;
    assert!(
        diff["result"]["summary"]["semantic_changes"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    assert!(
        diff["result"]["visual"]["page_diffs"]
            .as_array()
            .is_some_and(|pages| !pages.is_empty())
    );
    Ok(())
}
