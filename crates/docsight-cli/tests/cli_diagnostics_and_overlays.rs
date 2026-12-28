use std::path::PathBuf;
use std::process::Command;
use tempfile::tempdir;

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

#[test]
fn doctor_human_json_and_fonts_with_document_and_cache() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let cache_dir = dir.path().join("absent-cache");
    let cache_str = cache_dir.to_str().ok_or("invalid cache path")?;

    let human = docsight().args(["doctor"]).output()?;
    assert_eq!(human.status.code(), Some(0));
    let human_text = String::from_utf8(human.stdout)?;
    assert!(human_text.contains("Requested"));
    assert!(human_text.contains("Resolved"));
    assert!(human_text.contains("Status"));
    assert!(human_text.contains("Sandbox:"));
    assert!(human_text.contains("Environment:"));
    assert!(human_text.contains("Integrity:"));

    let json_out = docsight()
        .args(["--cache-dir", cache_str, "doctor", "--json"])
        .output()?;
    assert_eq!(json_out.status.code(), Some(0));
    let json_env: serde_json::Value = serde_json::from_slice(&json_out.stdout)?;
    assert_eq!(json_env["schema"], "docsight.agent/v2");
    assert!(json_env["engine"].is_string());
    let json_val = &json_env["result"];
    assert_eq!(json_val["schema"], "docsight.doctor/v1");
    assert_eq!(json_val["mode"], "summary");
    assert!(
        json_val["fonts"]["faces"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );
    assert!(json_val["sandbox"]["platform"].is_string());
    assert!(json_val["environment"]["os"].is_string());
    assert!(json_val["environment"]["arch"].is_string());
    assert!(
        json_val["environment"]["logical_cpus"]
            .as_u64()
            .is_some_and(|cpus| cpus >= 1)
    );
    assert_eq!(json_val["environment"]["in_sandbox_worker"], false);
    assert_eq!(json_val["environment"]["temp_dir"]["writable"], true);
    assert!(json_val["environment"]["sandbox_probe"]["available"].is_boolean());
    assert!(json_val["environment"]["active_limits"].is_object());
    assert_eq!(json_val["integrity"]["ready"], true);
    assert_eq!(json_val["integrity"]["fonts_ok"], true);
    assert_eq!(json_val["integrity"]["sandbox_ok"], true);
    assert_eq!(json_val["integrity"]["temp_dir_ok"], true);
    assert_eq!(json_val["integrity"]["cache_status"], "absent");
    assert_eq!(json_val["cache"]["exists"], false);
    assert_eq!(json_val["cache"]["quarantined_count"], 0);
    assert_eq!(json_val["cache"]["temp_file_count"], 0);
    assert!(!cache_dir.exists());

    let degraded_cache = dir.path().join("degraded-cache");
    let quarantine_dir = degraded_cache.join("v1").join("quarantine");
    std::fs::create_dir_all(&quarantine_dir)?;
    std::fs::write(quarantine_dir.join("bad.entry"), b"corrupt")?;
    let degraded_str = degraded_cache.to_str().ok_or("invalid degraded path")?;
    let degraded_out = docsight()
        .args(["--cache-dir", degraded_str, "doctor", "--json"])
        .output()?;
    assert_eq!(degraded_out.status.code(), Some(0));
    let degraded_env: serde_json::Value = serde_json::from_slice(&degraded_out.stdout)?;
    assert_eq!(degraded_env["result"]["cache"]["exists"], true);
    assert_eq!(degraded_env["result"]["cache"]["quarantined_count"], 1);
    assert_eq!(
        degraded_env["result"]["integrity"]["cache_status"],
        "degraded"
    );
    assert_eq!(degraded_env["result"]["integrity"]["ready"], false);

    let healthy_cache = dir.path().join("healthy-cache");
    std::fs::create_dir_all(healthy_cache.join("v1").join("entries"))?;
    let healthy_str = healthy_cache.to_str().ok_or("invalid healthy path")?;
    let healthy_out = docsight()
        .args(["--cache-dir", healthy_str, "doctor", "--json"])
        .output()?;
    assert_eq!(healthy_out.status.code(), Some(0));
    let healthy_env: serde_json::Value = serde_json::from_slice(&healthy_out.stdout)?;
    assert_eq!(healthy_env["result"]["cache"]["exists"], true);
    assert_eq!(healthy_env["result"]["cache"]["quarantined_count"], 0);
    assert_eq!(
        healthy_env["result"]["integrity"]["cache_status"],
        "healthy"
    );
    assert_eq!(healthy_env["result"]["integrity"]["ready"], true);

    let ndjson_out = docsight().args(["--ndjson", "doctor"]).output()?;
    assert_eq!(ndjson_out.status.code(), Some(0));
    let ndjson_text = String::from_utf8(ndjson_out.stdout)?;
    let ndjson_lines: Vec<serde_json::Value> = ndjson_text
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(ndjson_lines.len(), 3);
    assert_eq!(ndjson_lines[0]["seq"], 1);
    assert_eq!(ndjson_lines[0]["type"], "meta");
    assert_eq!(ndjson_lines[0]["scope"], "doctor");
    assert_eq!(ndjson_lines[1]["seq"], 2);
    assert_eq!(ndjson_lines[1]["type"], "doctor");
    assert_eq!(ndjson_lines[1]["schema"], "docsight.doctor/v1");
    assert_eq!(ndjson_lines[1]["mode"], "summary");
    assert_eq!(ndjson_lines[2]["seq"], 3);
    assert_eq!(ndjson_lines[2]["type"], "done");
    assert_eq!(ndjson_lines[2]["limits"]["truncated"], false);

    let sandbox_cache = docsight()
        .args(["--sandbox", "--cache-dir", cache_str, "doctor", "--json"])
        .output()?;
    assert_eq!(sandbox_cache.status.code(), Some(2));
    assert!(sandbox_cache.stdout.is_empty());

    let fonts_only = docsight().args(["doctor", "fonts", "--json"]).output()?;
    assert_eq!(fonts_only.status.code(), Some(0));
    let fonts_env: serde_json::Value = serde_json::from_slice(&fonts_only.stdout)?;
    assert_eq!(fonts_env["schema"], "docsight.agent/v2");
    assert!(fonts_env["engine"].is_string());
    let fonts_val = &fonts_env["result"];
    assert_eq!(fonts_val["mode"], "fonts");
    assert!(
        fonts_val["fonts"]["resolutions"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );

    let fonts_ndjson = docsight().args(["--ndjson", "doctor", "fonts"]).output()?;
    assert_eq!(fonts_ndjson.status.code(), Some(0));
    let fonts_ndjson_text = String::from_utf8(fonts_ndjson.stdout)?;
    let fonts_ndjson_lines: Vec<serde_json::Value> = fonts_ndjson_text
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(fonts_ndjson_lines.len(), 3);
    assert_eq!(fonts_ndjson_lines[0]["type"], "meta");
    assert_eq!(fonts_ndjson_lines[1]["type"], "doctor");
    assert_eq!(fonts_ndjson_lines[1]["mode"], "fonts");
    assert_eq!(fonts_ndjson_lines[2]["type"], "done");

    let docx_path = fixture("sample_features.docx");
    let docx_str = docx_path.to_str().ok_or("invalid docx path")?;
    let fonts_docx = docsight()
        .args(["--agent", "doctor", "fonts", docx_str])
        .output()?;
    assert_eq!(fonts_docx.status.code(), Some(0));
    let docx_val: serde_json::Value = serde_json::from_slice(&fonts_docx.stdout)?;
    assert_eq!(docx_val["result"]["mode"], "fonts");
    assert!(
        docx_val["result"]["fonts"]["resolutions"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );

    let pdf_path = fixture("sample_render.pdf");
    let pdf_str = pdf_path.to_str().ok_or("invalid pdf path")?;
    let fonts_pdf = docsight()
        .args(["--agent", "doctor", "fonts", pdf_str])
        .output()?;
    assert_eq!(fonts_pdf.status.code(), Some(0));
    let pdf_val: serde_json::Value = serde_json::from_slice(&fonts_pdf.stdout)?;
    assert_eq!(pdf_val["result"]["mode"], "fonts");
    Ok(())
}

#[test]
fn explain_reports_docx_layout_causality_pdf_geometry_and_missing_object_exit()
-> Result<(), Box<dyn std::error::Error>> {
    let docx_path = fixture("sample_headings.docx");
    let docx_str = docx_path.to_str().ok_or("invalid docx path")?;
    let outline = docsight().args(["--agent", "outline", docx_str]).output()?;
    assert_eq!(outline.status.code(), Some(0));
    let outline_val: serde_json::Value = serde_json::from_slice(&outline.stdout)?;
    let heading_id = outline_val["result"]["headings"][0]["id"]
        .as_str()
        .ok_or("missing docx heading id")?;

    let base_human = docsight()
        .args(["explain", docx_str, heading_id])
        .output()?;
    assert_eq!(base_human.status.code(), Some(0));
    let human_text = String::from_utf8(base_human.stdout)?;
    assert!(human_text.contains(heading_id));
    assert!(human_text.contains("Kind: heading"));

    let docx_layout = docsight()
        .args(["--agent", "explain", docx_str, heading_id, "--layout"])
        .output()?;
    assert_eq!(docx_layout.status.code(), Some(0));
    let docx_val: serde_json::Value = serde_json::from_slice(&docx_layout.stdout)?;
    assert_eq!(docx_val["result"]["object_id"], heading_id);
    assert_eq!(
        docx_val["result"]["layout"]["layout_mode"],
        "docx_flow_pagination"
    );
    assert!(docx_val["result"]["layout"]["pagination_action"].is_string());
    assert!(
        docx_val["result"]["layout"]["section"]["columns"]
            .as_u64()
            .is_some()
    );

    let pdf_path = fixture("sample_semantic.pdf");
    let pdf_str = pdf_path.to_str().ok_or("invalid pdf path")?;
    let pdf_text = docsight().args(["--agent", "text", pdf_str]).output()?;
    assert_eq!(pdf_text.status.code(), Some(0));
    let pdf_text_val: serde_json::Value = serde_json::from_slice(&pdf_text.stdout)?;
    let pdf_obj_id = pdf_text_val["result"]["blocks"][0]["id"]
        .as_str()
        .ok_or("missing pdf block id")?;

    let pdf_layout = docsight()
        .args(["--agent", "explain", pdf_str, pdf_obj_id, "--layout"])
        .output()?;
    assert_eq!(pdf_layout.status.code(), Some(0));
    let pdf_val: serde_json::Value = serde_json::from_slice(&pdf_layout.stdout)?;
    assert_eq!(
        pdf_val["result"]["layout"]["layout_mode"],
        "fixed_pdf_geometry"
    );
    assert!(pdf_val["result"]["layout"]["page"]["media_box"].is_object());
    assert!(pdf_val["result"]["layout"]["page"]["crop_box"].is_object());

    let missing = docsight()
        .args(["--agent", "explain", docx_str, "p_0000000000000000"])
        .output()?;
    assert_eq!(missing.status.code(), Some(21));
    Ok(())
}

#[test]
fn render_debug_boxes_labels_and_svg_for_docx_and_pdf() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let docx_path = fixture("sample_headings.docx");
    let docx_str = docx_path.to_str().ok_or("invalid docx path")?;
    let pdf_path = fixture("sample_render.pdf");
    let pdf_str = pdf_path.to_str().ok_or("invalid pdf path")?;

    let invalid_labels = docsight()
        .args([
            "render",
            docx_str,
            "--page",
            "1",
            "--labels",
            "--out",
            dir.path().join("bad.png").to_str().ok_or("invalid path")?,
        ])
        .output()?;
    assert_eq!(invalid_labels.status.code(), Some(2));

    let invalid_trace = docsight()
        .args([
            "render",
            docx_str,
            "--page",
            "1",
            "--format",
            "svg",
            "--trace",
            dir.path()
                .join("bad.dstrace")
                .to_str()
                .ok_or("invalid path")?,
            "--out",
            dir.path().join("bad.svg").to_str().ok_or("invalid path")?,
        ])
        .output()?;
    assert_eq!(invalid_trace.status.code(), Some(2));

    let docx_plain = dir.path().join("docx_plain.png");
    let docx_boxes = dir.path().join("docx_boxes.png");
    let r1 = docsight()
        .args([
            "render",
            docx_str,
            "--page",
            "1",
            "--dpi",
            "72",
            "--out",
            docx_plain.to_str().ok_or("invalid path")?,
        ])
        .output()?;
    assert_eq!(r1.status.code(), Some(0));
    let r2 = docsight()
        .args([
            "render",
            docx_str,
            "--page",
            "1",
            "--dpi",
            "72",
            "--debug-boxes",
            "--labels",
            "--out",
            docx_boxes.to_str().ok_or("invalid path")?,
        ])
        .output()?;
    assert_eq!(r2.status.code(), Some(0));
    let plain_bytes = std::fs::read(&docx_plain)?;
    let boxes_bytes = std::fs::read(&docx_boxes)?;
    assert_ne!(plain_bytes, boxes_bytes);
    assert!(boxes_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    let pdf_boxes = dir.path().join("pdf_boxes.png");
    let pdf_r = docsight()
        .args([
            "render",
            pdf_str,
            "--page",
            "1",
            "--dpi",
            "72",
            "--debug-boxes",
            "--labels",
            "--out",
            pdf_boxes.to_str().ok_or("invalid path")?,
        ])
        .output()?;
    assert_eq!(pdf_r.status.code(), Some(0));
    assert!(std::fs::read(&pdf_boxes)?.starts_with(b"\x89PNG\r\n\x1a\n"));

    let docx_svg_1 = dir.path().join("docx_1.svg");
    let docx_svg_2 = dir.path().join("docx_2.svg");
    let svg1 = docsight()
        .args([
            "--agent",
            "render",
            docx_str,
            "--page",
            "1",
            "--dpi",
            "72",
            "--format",
            "svg",
            "--debug-boxes",
            "--labels",
            "--out",
            docx_svg_1.to_str().ok_or("invalid path")?,
        ])
        .output()?;
    assert_eq!(svg1.status.code(), Some(0));
    let svg1_json: serde_json::Value = serde_json::from_slice(&svg1.stdout)?;
    assert_eq!(svg1_json["result"]["media_type"], "image/svg+xml");

    let svg2 = docsight()
        .args([
            "render",
            docx_str,
            "--page",
            "1",
            "--dpi",
            "72",
            "--format",
            "svg",
            "--debug-boxes",
            "--labels",
            "--out",
            docx_svg_2.to_str().ok_or("invalid path")?,
        ])
        .output()?;
    assert_eq!(svg2.status.code(), Some(0));
    let svg_bytes_1 = std::fs::read(&docx_svg_1)?;
    let svg_bytes_2 = std::fs::read(&docx_svg_2)?;
    assert_eq!(svg_bytes_1, svg_bytes_2);
    let svg_text = String::from_utf8(svg_bytes_1)?;
    assert!(svg_text.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
    assert!(svg_text.contains("<svg "));
    assert!(svg_text.contains("viewBox="));
    assert!(svg_text.contains("<g id=\"docsight-debug-boxes\">"));
    assert!(svg_text.contains("</svg>"));

    let pdf_svg = dir.path().join("pdf.svg");
    let pdf_svg_out = docsight()
        .args([
            "--agent",
            "render",
            pdf_str,
            "--page",
            "1",
            "--dpi",
            "72",
            "--format",
            "svg",
            "--debug-boxes",
            "--labels",
            "--out",
            pdf_svg.to_str().ok_or("invalid path")?,
        ])
        .output()?;
    assert_eq!(pdf_svg_out.status.code(), Some(0));
    let pdf_svg_json: serde_json::Value = serde_json::from_slice(&pdf_svg_out.stdout)?;
    assert_eq!(pdf_svg_json["result"]["media_type"], "image/svg+xml");
    let pdf_svg_text = std::fs::read_to_string(&pdf_svg)?;
    assert!(pdf_svg_text.contains("<svg "));
    assert!(pdf_svg_text.contains("<g id=\"docsight-debug-boxes\">"));
    assert!(pdf_svg_text.contains("</svg>"));
    Ok(())
}
