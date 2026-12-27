#[path = "../../../fixtures/pdf_fixture.rs"]
mod pdf_fixture;

use serde_json::{Map, Value, json};
use sha2::Digest;
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn docsight() -> Command {
    Command::new(env!("CARGO_BIN_EXE_docsight"))
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/validation")
        .join(name)
}

fn schema_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../schemas/v2")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha2::Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err("invalid base64 length".to_owned());
    }
    let val = |b: u8| -> Result<u8, String> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(format!("invalid base64 byte {b}")),
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

fn load_schema_ref(reference: &str, root: &Value) -> Result<(Value, Value), String> {
    if let Some(fragment) = reference.strip_prefix('#') {
        let target = root
            .pointer(fragment)
            .cloned()
            .ok_or_else(|| format!("unresolved local ref {reference}"))?;
        return Ok((root.clone(), target));
    }
    let prefix = "https://docsight.dev/schemas/v2/";
    let rest = reference
        .strip_prefix(prefix)
        .ok_or_else(|| format!("unsupported ref {reference}"))?;
    let (file, fragment) = match rest.split_once('#') {
        Some((file, frag)) => (file, Some(frag)),
        None => (rest, None),
    };
    let path = schema_dir().join(file);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let loaded: Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let target = match fragment {
        Some(frag) => loaded
            .pointer(frag)
            .cloned()
            .ok_or_else(|| format!("unresolved fragment #{frag} in {file}"))?,
        None => loaded.clone(),
    };
    Ok((loaded, target))
}

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn matches_pattern(text: &str, pattern: &str) -> Result<bool, String> {
    match pattern {
        "^[0-9a-f]{64}$" => Ok(is_lower_hex(text, 64)),
        "^doc_[0-9a-f]{32}$" => Ok(text
            .strip_prefix("doc_")
            .is_some_and(|rest| is_lower_hex(rest, 32))),
        "^sect_[0-9a-f]{32}$" => Ok(text
            .strip_prefix("sect_")
            .is_some_and(|rest| is_lower_hex(rest, 32))),
        "^lin_[0-9a-f]{32}$" => Ok(text
            .strip_prefix("lin_")
            .is_some_and(|rest| is_lower_hex(rest, 32))),
        "^[a-z]+_[0-9a-f]{32}$" => Ok(text.rsplit_once('_').is_some_and(|(prefix, hex)| {
            !prefix.is_empty()
                && prefix.bytes().all(|b| b.is_ascii_lowercase())
                && is_lower_hex(hex, 32)
        })),
        "^[a-z_]+_[0-9a-f]{32}$" => Ok(text.rsplit_once('_').is_some_and(|(prefix, hex)| {
            !prefix.is_empty()
                && prefix.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                && is_lower_hex(hex, 32)
        })),
        "^diff_p[0-9]{4,}\\.png$" => Ok(text
            .strip_prefix("diff_p")
            .and_then(|rest| rest.strip_suffix(".png"))
            .is_some_and(|digits| digits.len() >= 4 && digits.bytes().all(|b| b.is_ascii_digit()))),
        "^p\\. [0-9]+$" => Ok(text.strip_prefix("p. ").is_some_and(|digits| {
            !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
        })),
        "^[^\\u0000]*$" => Ok(!text.contains('\0')),
        "^https://docsight\\.dev/" => Ok(text.starts_with("https://docsight.dev/")),
        other => Err(format!("unsupported schema pattern {other}")),
    }
}

fn validate_schema(
    root: &Value,
    schema: &Value,
    value: &Value,
    pointer: &str,
    errors: &mut Vec<String>,
) {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        match load_schema_ref(reference, root) {
            Ok((next_root, target)) => {
                validate_schema(&next_root, &target, value, pointer, errors);
            }
            Err(err) => errors.push(format!("{pointer}: {err}")),
        }
        return;
    }
    if let Some(variants) = schema.get("oneOf").and_then(Value::as_array) {
        let mut matched = 0usize;
        for variant in variants {
            let mut probe = Vec::new();
            validate_schema(root, variant, value, pointer, &mut probe);
            if probe.is_empty() {
                matched += 1;
            }
        }
        if matched != 1 {
            errors.push(format!("{pointer}: matched {matched} oneOf variants"));
        }
    }
    if let Some(variants) = schema.get("anyOf").and_then(Value::as_array) {
        let ok = variants.iter().any(|variant| {
            let mut probe = Vec::new();
            validate_schema(root, variant, value, pointer, &mut probe);
            probe.is_empty()
        });
        if !ok {
            errors.push(format!("{pointer}: matched no anyOf variant"));
        }
    }
    if let Some(expected) = schema.get("const")
        && expected != value
    {
        errors.push(format!("{pointer}: expected const {expected}, got {value}"));
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        errors.push(format!("{pointer}: value {value} not in enum"));
    }
    if let Some(declared) = schema.get("type") {
        let names: Vec<&str> = match declared {
            Value::String(name) => vec![name.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let ok = names.iter().any(|name| match *name {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => false,
        });
        if !ok {
            errors.push(format!("{pointer}: {value} is not of type {names:?}"));
        }
    }
    if let Some(text) = value.as_str() {
        if let Some(min_len) = schema.get("minLength").and_then(Value::as_u64)
            && (text.chars().count() as u64) < min_len
        {
            errors.push(format!("{pointer}: string shorter than {min_len}"));
        }
        if let Some(max_len) = schema.get("maxLength").and_then(Value::as_u64)
            && (text.chars().count() as u64) > max_len
        {
            errors.push(format!("{pointer}: string longer than {max_len}"));
        }
        if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
            match matches_pattern(text, pattern) {
                Ok(true) => {}
                Ok(false) => errors.push(format!("{pointer}: {text:?} failed pattern {pattern}")),
                Err(err) => errors.push(format!("{pointer}: {err}")),
            }
        }
    }
    if let Some(num) = value.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
            && num < min
        {
            errors.push(format!("{pointer}: {num} < {min}"));
        }
        if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
            && num > max
        {
            errors.push(format!("{pointer}: {num} > {max}"));
        }
    }
    if let Some(items) = value.as_array()
        && let Some(item_schema) = schema.get("items")
    {
        for (idx, item) in items.iter().enumerate() {
            validate_schema(root, item_schema, item, &format!("{pointer}/{idx}"), errors);
        }
    }
    if let Some(object) = value.as_object() {
        validate_object(root, schema, object, pointer, errors);
    }
}

fn validate_object(
    root: &Value,
    schema: &Value,
    object: &Map<String, Value>,
    pointer: &str,
    errors: &mut Vec<String>,
) {
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for field in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(field) {
                errors.push(format!("{pointer}: missing required field {field}"));
            }
        }
    }
    let props = schema.get("properties").and_then(Value::as_object);
    for (key, child) in object {
        match (
            props.and_then(|map| map.get(key)),
            schema.get("additionalProperties"),
        ) {
            (Some(child_schema), _) => {
                validate_schema(
                    root,
                    child_schema,
                    child,
                    &format!("{pointer}/{key}"),
                    errors,
                );
            }
            (None, Some(Value::Bool(false))) => {
                errors.push(format!("{pointer}: undeclared field {key}"));
            }
            (None, Some(extra)) if extra.is_object() => {
                validate_schema(root, extra, child, &format!("{pointer}/{key}"), errors);
            }
            _ => {}
        }
    }
}

struct McpSession {
    child: std::process::Child,
    reader: BufReader<std::process::ChildStdout>,
    output: tempfile::TempDir,
    _policy: tempfile::NamedTempFile,
}

impl McpSession {
    fn start(
        roots: &[&Path],
        extra_policy: Option<Value>,
        with_write_root: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let output = tempfile::tempdir()?;
        let mut policy_file = tempfile::NamedTempFile::new()?;
        let mut read_roots = vec![
            fixture("sample_features.docx")
                .parent()
                .ok_or("fixture parent")?
                .canonicalize()?,
        ];
        for root in roots {
            read_roots.push(root.canonicalize()?);
        }
        let tools: Value = serde_json::from_str(include_str!("../src/mcp/tools.json"))?;
        let allow_inline = extra_policy
            .as_ref()
            .and_then(|v| v.get("allow_inline_images"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let allowed_tools: Vec<&str> = tools
            .as_array()
            .ok_or("tools array")?
            .iter()
            .filter_map(|t| t["name"].as_str())
            .filter(|name| {
                with_write_root
                    || (*name != "create_bundle" && (*name != "render_crop" || allow_inline))
            })
            .collect();
        let mut config = json!({
            "schema": "docsight.mcp-policy/v1",
            "read_roots": read_roots,
            "allowed_tools": allowed_tools
        });
        if with_write_root {
            config["write_root"] = json!(output.path());
        }
        if let Some(extra) = extra_policy
            && let Some(extra_obj) = extra.as_object()
            && let Some(cfg_obj) = config.as_object_mut()
        {
            for (k, v) in extra_obj {
                cfg_obj.insert(k.clone(), v.clone());
            }
        }
        serde_json::to_writer(policy_file.as_file_mut(), &config)?;
        policy_file.flush()?;
        let mut child = docsight()
            .args(["mcp", "--policy"])
            .arg(policy_file.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().ok_or("stdout missing")?;
        Ok(Self {
            child,
            reader: BufReader::new(stdout),
            output,
            _policy: policy_file,
        })
    }

    fn request(&mut self, value: Value) -> Result<Value, Box<dyn std::error::Error>> {
        let stdin = self.child.stdin.as_mut().ok_or("stdin closed")?;
        stdin.write_all(value.to_string().as_bytes())?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        let mut line = String::new();
        self.reader.read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    }

    fn call(
        &mut self,
        id: u64,
        name: &str,
        arguments: Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.request(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        }))
    }
}

impl Drop for McpSession {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

fn build_multi_warning_pdf(repeat: usize) -> Vec<u8> {
    let mut dict = String::from("/Root 1 0 R");
    for _ in 0..repeat {
        dict.push_str(" /Root 1 0 R");
    }
    let mut bytes = pdf_fixture::build_outline_pdf(
        "BT /F1 12 Tf 20 70 Td (Generic sample text) Tj ET",
        "[0 0 300 100]",
    );
    let pos = bytes
        .windows(7)
        .rposition(|window| window == b"trailer")
        .unwrap_or(bytes.len());
    if let Ok(suffix) = String::from_utf8(bytes.split_off(pos)) {
        let updated = suffix.replace("/Root 1 0 R", &dict);
        bytes.extend_from_slice(updated.as_bytes());
    }
    bytes
}

#[test]
fn mcp_tools_list_declares_output_schemas_and_responses_conform()
-> Result<(), Box<dyn std::error::Error>> {
    let mut session = McpSession::start(&[], None, true)?;
    let list = session.request(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list"
    }))?;
    assert!(
        serde_json::to_vec(&list)?.len() < 32_768,
        "tools/list must fit within minimum policy max_response_bytes"
    );
    let tools = list["result"]["tools"]
        .as_array()
        .ok_or("tools array missing")?;
    assert_eq!(tools.len(), 21);
    for tool in tools {
        let name = tool["name"].as_str().ok_or("tool name missing")?;
        let schema = tool["outputSchema"]
            .as_object()
            .ok_or_else(|| format!("{name} missing outputSchema"))?;
        assert!(!schema.is_empty(), "{name} outputSchema is empty");
    }

    let sample = fixture("sample_features.docx");
    let headings = fixture("sample_headings.docx");
    let tables_doc = fixture("sample_tables.docx");
    let table_list = session.call(2, "list_tables", json!({"path": tables_doc}))?;
    assert_eq!(table_list["result"]["isError"], false, "{table_list}");
    let table_id = table_list["result"]["structuredContent"]["tables"][0]["id"]
        .as_str()
        .ok_or("missing table id")?
        .to_owned();
    let page = session.call(3, "get_page", json!({"path": sample, "page": 1}))?;
    assert_eq!(page["result"]["isError"], false, "{page}");
    let span_id = page["result"]["structuredContent"]["spans"][0]["id"]
        .as_str()
        .ok_or("missing span id")?
        .to_owned();

    let bundle_path = session.output.path().join("proof.dse");
    let crop_path = session.output.path().join("crop.png");

    let bundle_res = session.call(
        4,
        "create_bundle",
        json!({"path": sample, "page": 1, "dpi": 36, "out": bundle_path}),
    )?;
    assert_eq!(bundle_res["result"]["isError"], false, "{bundle_res}");

    let calls = vec![
        ("inspect_document", json!({"path": sample})),
        (
            "search_document",
            json!({"path": headings, "query": "Dados", "mode": "literal"}),
        ),
        ("get_page", json!({"path": sample, "page": 1})),
        (
            "get_region",
            json!({"path": sample, "page": 1, "point": "100,100"}),
        ),
        (
            "compare_documents",
            json!({"before": sample, "after": sample}),
        ),
        ("verify_document", json!({"path": sample})),
        (
            "get_evidence",
            json!({"path": sample, "object_id": span_id, "dpi": 36}),
        ),
        ("replay_bundle", json!({"bundle_path": bundle_path})),
        ("get_overview", json!({"path": sample})),
        ("get_outline", json!({"path": headings})),
        ("get_text", json!({"path": sample})),
        ("get_images", json!({"path": sample})),
        ("get_links", json!({"path": sample})),
        ("list_tables", json!({"path": tables_doc})),
        (
            "get_table",
            json!({"path": tables_doc, "object_id": table_id, "format": "markdown"}),
        ),
        ("get_context", json!({"path": sample, "object_id": span_id})),
        ("resolve_target", json!({"path": headings, "text": "Dados"})),
        ("get_peek", json!({"path": sample, "page": 1})),
        ("get_focus", json!({"path": sample, "pages": "1..1"})),
        (
            "render_crop",
            json!({"path": sample, "page": 1, "dpi": 36, "out": crop_path}),
        ),
    ];

    for (idx, (name, args)) in calls.into_iter().enumerate() {
        let response = session.call((idx + 10) as u64, name, args)?;
        assert_eq!(response["result"]["isError"], false, "{name}: {response}");
        let structured = &response["result"]["structuredContent"];
        assert!(structured.is_object(), "{name} missing structuredContent");
        let tool_schema = tools.iter().find(|tool| tool["name"] == name).ok_or(name)?;
        let mut errors = Vec::new();
        validate_schema(
            &tool_schema["outputSchema"],
            &tool_schema["outputSchema"],
            structured,
            name,
            &mut errors,
        );
        assert!(
            errors.is_empty(),
            "{name} structuredContent schema mismatch:\n{}\nvalue={structured}",
            errors.join("\n")
        );
    }
    let mut bundle_errors = Vec::new();
    let create_bundle_schema = tools
        .iter()
        .find(|tool| tool["name"] == "create_bundle")
        .ok_or("create_bundle")?;
    validate_schema(
        &create_bundle_schema["outputSchema"],
        &create_bundle_schema["outputSchema"],
        &bundle_res["result"]["structuredContent"],
        "create_bundle",
        &mut bundle_errors,
    );
    assert!(
        bundle_errors.is_empty(),
        "create_bundle mismatch:\n{}",
        bundle_errors.join("\n")
    );
    Ok(())
}

#[test]
fn mcp_collection_pagination_budget_select_and_text_limit() -> Result<(), Box<dyn std::error::Error>>
{
    let mut session = McpSession::start(&[], None, true)?;
    let sample = fixture("sample_features.docx");
    let headings = fixture("sample_headings.docx");

    let full_text = session.call(1, "get_text", json!({"path": sample}))?;
    let expected_ids: Vec<String> = full_text["result"]["structuredContent"]["blocks"]
        .as_array()
        .ok_or("blocks missing")?
        .iter()
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .collect();
    assert!(expected_ids.len() > 3);

    let mut collected = Vec::new();
    let mut token: Option<String> = None;
    let mut next_id = 10_u64;
    loop {
        let mut args = json!({"path": sample, "max_items": 2});
        if let Some(ref tok) = token {
            args["continue_token"] = json!(tok);
        }
        let res = session.call(next_id, "get_text", args)?;
        next_id += 1;
        assert_eq!(res["result"]["isError"], false, "{res}");
        let sc = &res["result"]["structuredContent"];
        for item in sc["blocks"].as_array().ok_or("blocks")? {
            collected.push(item["id"].as_str().ok_or("id")?.to_owned());
        }
        if sc["truncated"].as_bool() == Some(true) {
            token = Some(
                sc["continuation_token"]
                    .as_str()
                    .ok_or("missing continuation_token")?
                    .to_owned(),
            );
        } else {
            break;
        }
    }
    assert_eq!(collected, expected_ids);
    let unique: BTreeSet<_> = collected.iter().collect();
    assert_eq!(unique.len(), collected.len());

    let wrong_tool = session.call(
        next_id,
        "get_outline",
        json!({
            "path": headings,
            "continue_token": token.unwrap_or_else(|| "00".to_owned())
        }),
    )?;
    assert_eq!(wrong_tool["result"]["isError"], true);

    let text_limited = session.call(
        100,
        "get_text",
        json!({"path": sample, "max_items": 3, "text_limit": 5, "select": ["id", "text"]}),
    )?;
    assert_eq!(text_limited["result"]["isError"], false, "{text_limited}");
    let sc = &text_limited["result"]["structuredContent"];
    assert_eq!(sc["text_truncated"], true);
    for item in sc["blocks"].as_array().ok_or("blocks")? {
        assert!(item.get("kind").is_none());
        let text = item["text"].as_str().ok_or("text")?;
        assert!(text.chars().count() <= 5);
    }

    let budgeted = session.call(101, "get_text", json!({"path": sample, "budget": 600}))?;
    assert_eq!(budgeted["result"]["isError"], false, "{budgeted}");
    assert_eq!(
        budgeted["result"]["structuredContent"]["truncated"],
        json!(true)
    );
    assert!(
        budgeted["result"]["structuredContent"]["continuation_token"]
            .as_str()
            .is_some()
    );
    assert!(budgeted["result"]["structuredContent"]["projection"].is_object());

    let search_first = session.call(
        102,
        "search_document",
        json!({"path": headings, "query": "Dados", "max_items": 1}),
    )?;
    assert_eq!(search_first["result"]["isError"], false, "{search_first}");
    let search_tok = search_first["result"]["structuredContent"]["continuation_token"]
        .as_str()
        .ok_or("search continuation_token")?
        .to_owned();
    let search_next = session.call(
        103,
        "search_document",
        json!({"path": headings, "query": "Dados", "max_items": 1, "continue_token": search_tok}),
    )?;
    assert_eq!(search_next["result"]["isError"], false, "{search_next}");

    let page = session.call(104, "get_page", json!({"path": sample, "page": 1}))?;
    let span_id = page["result"]["structuredContent"]["spans"][0]["id"]
        .as_str()
        .ok_or("span id")?
        .to_owned();
    let compact_ctx = session.call(
        105,
        "get_context",
        json!({"path": sample, "object_id": span_id, "budget_profile": "compact"}),
    )?;
    assert_eq!(compact_ctx["result"]["isError"], false, "{compact_ctx}");
    let ctx_obj = &compact_ctx["result"]["structuredContent"]["context"];
    assert!(ctx_obj.get("content").is_none());
    assert!(ctx_obj.get("neighbors").is_none());
    assert!(ctx_obj.get("geometry").is_none());
    assert!(ctx_obj.get("fidelity").is_none());
    assert!(ctx_obj.get("provenance").is_none());
    assert_eq!(
        compact_ctx["result"]["structuredContent"]["projection"]["selected_profile"],
        "compact"
    );

    let diff_res = session.call(
        106,
        "compare_documents",
        json!({"before": sample, "after": headings, "max_items": 1}),
    )?;
    assert_eq!(diff_res["result"]["isError"], false, "{diff_res}");
    assert!(
        diff_res["result"]["structuredContent"]
            .get("returned_records")
            .is_some()
    );
    let diff_profile = session.call(
        107,
        "compare_documents",
        json!({"before": sample, "after": headings, "budget_profile": "compact"}),
    )?;
    assert_eq!(diff_profile["result"]["isError"], true, "{diff_profile}");
    assert!(diff_profile.to_string().contains("USAGE"), "{diff_profile}");
    Ok(())
}

#[test]
fn mcp_render_crop_inline_image_is_policy_gated() -> Result<(), Box<dyn std::error::Error>> {
    let sample = fixture("sample_features.docx");

    let mut disabled = McpSession::start(&[], None, true)?;
    let denied = disabled.call(
        1,
        "render_crop",
        json!({"path": sample, "page": 1, "dpi": 36, "inline_image": true}),
    )?;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert!(denied.to_string().contains("ACCESS_DENIED"), "{denied}");

    let missing_dest = disabled.call(2, "render_crop", json!({"path": sample, "page": 1}))?;
    assert_eq!(missing_dest["result"]["isError"], true, "{missing_dest}");
    assert!(missing_dest.to_string().contains("USAGE"), "{missing_dest}");

    let mut inline_only =
        McpSession::start(&[], Some(json!({"allow_inline_images": true})), false)?;
    let ok = inline_only.call(
        3,
        "render_crop",
        json!({"path": sample, "page": 1, "dpi": 36, "inline_image": true}),
    )?;
    assert_eq!(ok["result"]["isError"], false, "{ok}");
    let sc = &ok["result"]["structuredContent"];
    assert_eq!(sc["inline_image"], true);
    assert!(sc.get("output_path").is_none());
    let content = ok["result"]["content"].as_array().ok_or("content")?;
    let image_block = content
        .iter()
        .find(|item| item["type"] == "image")
        .ok_or("image block missing")?;
    assert_eq!(image_block["mimeType"], "image/png");
    assert_eq!(
        image_block["_meta"]["docsight"]["trust"],
        "untrusted_document"
    );
    let b64 = image_block["data"].as_str().ok_or("image data missing")?;
    let png = decode_base64(b64)?;
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(sc["output_bytes"].as_u64(), Some(png.len() as u64));
    assert_eq!(
        sc["output_sha256"].as_str(),
        Some(sha256_hex(&png).as_str())
    );

    let exact_len = png.len() as u64;
    let mut at_limit = McpSession::start(
        &[],
        Some(json!({"allow_inline_images": true, "max_inline_image_bytes": exact_len})),
        true,
    )?;
    let pass = at_limit.call(
        4,
        "render_crop",
        json!({"path": sample, "page": 1, "dpi": 36, "inline_image": true}),
    )?;
    assert_eq!(pass["result"]["isError"], false, "{pass}");

    let mut below_limit = McpSession::start(
        &[],
        Some(json!({"allow_inline_images": true, "max_inline_image_bytes": exact_len - 1})),
        true,
    )?;
    let out_file = below_limit.output.path().join("blocked.png");
    let fail = below_limit.call(
        5,
        "render_crop",
        json!({
            "path": sample,
            "page": 1,
            "dpi": 36,
            "out": out_file,
            "inline_image": true
        }),
    )?;
    assert_eq!(fail["result"]["isError"], true, "{fail}");
    assert!(fail.to_string().contains("RESOURCE_LIMIT"), "{fail}");
    assert!(!out_file.exists());
    Ok(())
}

#[test]
fn cli_and_mcp_warning_modes_preserve_counts_and_compact_output()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let pdf = dir.path().join("warnings.pdf");
    std::fs::write(&pdf, build_multi_warning_pdf(12))?;

    let default_out = docsight().args(["--agent", "inspect"]).arg(&pdf).output()?;
    let full_out = docsight()
        .args(["--agent", "--warning-mode", "full", "inspect"])
        .arg(&pdf)
        .output()?;
    assert!(default_out.status.success());
    assert!(full_out.status.success());
    assert_eq!(default_out.stdout, full_out.stdout);

    let summary_out = docsight()
        .args(["--agent", "--warning-mode", "summary", "inspect"])
        .arg(&pdf)
        .output()?;
    let codes_out = docsight()
        .args(["--agent", "--warning-mode", "codes", "inspect"])
        .arg(&pdf)
        .output()?;
    assert!(summary_out.status.success());
    assert!(codes_out.status.success());
    assert!(summary_out.stdout.len() < full_out.stdout.len());
    assert!(codes_out.stdout.len() <= summary_out.stdout.len());

    let full_val: Value = serde_json::from_slice(&full_out.stdout)?;
    let summary_val: Value = serde_json::from_slice(&summary_out.stdout)?;
    let codes_val: Value = serde_json::from_slice(&codes_out.stdout)?;
    let full_count: u64 = full_val["warnings"]
        .as_array()
        .ok_or("full warnings")?
        .iter()
        .map(|w| w["occurrences"].as_u64().unwrap_or(1))
        .sum();
    let summary_count: u64 = summary_val["warnings"]
        .as_array()
        .ok_or("summary warnings")?
        .iter()
        .map(|w| w["count"].as_u64().unwrap_or(0))
        .sum();
    let codes_count: u64 = codes_val["warnings"]
        .as_array()
        .ok_or("codes warnings")?
        .iter()
        .map(|w| w["count"].as_u64().unwrap_or(0))
        .sum();
    assert!(full_count >= 12);
    assert_eq!(summary_count, full_count);
    assert_eq!(codes_count, full_count);
    assert!(summary_val["warnings"][0].get("sample_message").is_some());
    assert!(codes_val["warnings"][0].get("sample_message").is_none());

    let mut session = McpSession::start(&[dir.path()], None, false)?;
    let mcp_default = session.call(1, "inspect_document", json!({"path": pdf}))?;
    let mcp_full = session.call(
        2,
        "inspect_document",
        json!({"path": pdf, "warning_mode": "full"}),
    )?;
    let mcp_summary = session.call(
        3,
        "inspect_document",
        json!({"path": pdf, "warning_mode": "summary"}),
    )?;
    let mcp_codes = session.call(
        4,
        "inspect_document",
        json!({"path": pdf, "warning_mode": "codes"}),
    )?;
    assert_eq!(
        mcp_default["result"]["content"],
        mcp_full["result"]["content"]
    );
    let summary_len = mcp_summary["result"]["content"].to_string().len();
    let full_len = mcp_full["result"]["content"].to_string().len();
    let codes_len = mcp_codes["result"]["content"].to_string().len();
    assert!(summary_len < full_len);
    assert!(codes_len <= summary_len);
    let mcp_summary_count: u64 = mcp_summary["result"]["content"]
        .as_array()
        .ok_or("summary content")?
        .iter()
        .skip(1)
        .filter_map(|item| item["text"].as_str())
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .map(|w| w["count"].as_u64().unwrap_or(0))
        .sum();
    assert_eq!(mcp_summary_count, full_count);
    Ok(())
}

#[test]
fn batch_executes_mixed_ops_with_error_isolation_and_sandbox()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let sample = fixture("sample_features.docx");
    let headings = fixture("sample_headings.docx");
    let tables_doc = fixture("sample_tables.docx");
    let normal_png = dir.path().join("batch_normal.png");
    let sandbox_png = dir.path().join("batch_sandbox.png");
    let missing = dir.path().join("does_not_exist.docx");

    let table_probe = docsight()
        .args(["--agent", "tables"])
        .arg(&tables_doc)
        .output()?;
    let table_json: Value = serde_json::from_slice(&table_probe.stdout)?;
    let table_id = table_json["result"]["tables"][0]["id"]
        .as_str()
        .ok_or("table id")?
        .to_owned();

    let lines = [
        json!({"id": "op-inspect", "command": "inspect", "args": {"path": sample}}).to_string(),
        json!({"id": "op-text", "command": "text", "args": {"path": sample, "max_items": 2}}).to_string(),
        json!({"id": "op-outline", "command": "outline", "args": {"path": headings}}).to_string(),
        json!({"id": "op-tables", "command": "tables", "args": {"path": tables_doc}}).to_string(),
        json!({"id": "op-table", "command": "table", "args": {"path": tables_doc, "object": table_id, "format": "csv"}}).to_string(),
        json!({"id": "op-images", "command": "images", "args": {"path": sample}}).to_string(),
        json!({"id": "op-links", "command": "links", "args": {"path": sample}}).to_string(),
        json!({"id": "op-find", "command": "find", "args": {"path": headings, "pattern": "Dados"}}).to_string(),
        json!({"id": "op-overview", "command": "overview", "args": {"path": sample}}).to_string(),
        json!({"id": "op-focus", "command": "focus", "args": {"path": sample, "pages": "1..1"}}).to_string(),
        json!({"id": "op-peek", "command": "peek", "args": {"path": sample, "page": 1}}).to_string(),
        json!({"id": "op-resolve", "command": "resolve", "args": {"path": headings, "text": "Dados"}}).to_string(),
        json!({"id": "op-diff", "command": "diff", "args": {"before": sample, "after": headings, "summary": true}}).to_string(),
        json!({"id": "op-render", "command": "render", "args": {"path": sample, "page": 1, "dpi": 36, "out": normal_png}}).to_string(),
        "{not-valid-json".to_owned(),
        json!({"id": "op-bad-cmd", "command": "unsupported_cmd", "args": {}}).to_string(),
        json!({"id": "op-missing", "command": "inspect", "args": {"path": missing}}).to_string(),
        json!({"id": "op-after", "command": "inspect", "args": {"path": sample}}).to_string(),
    ];
    let payload = format!("{}\n", lines.join("\n"));

    let mut child = docsight()
        .args(["--agent", "batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "batch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "expected clean stderr, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let results: Vec<Value> = std::str::from_utf8(&output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(results.len(), lines.len());
    for (idx, row) in results.iter().enumerate() {
        match idx {
            14 => {
                assert_eq!(row["id"], Value::Null);
                assert_eq!(row["ok"], false);
                assert!(row["exit_code"].as_u64().is_some());
            }
            15 => {
                assert_eq!(row["id"], "op-bad-cmd");
                assert_eq!(row["ok"], false);
            }
            16 => {
                assert_eq!(row["id"], "op-missing");
                assert_eq!(row["ok"], false);
            }
            _ => {
                assert_eq!(row["ok"], true, "row {idx} failed: {row}");
            }
        }
    }
    assert!(std::fs::read(&normal_png)?.starts_with(b"\x89PNG\r\n\x1a\n"));

    let bad_parent = dir.path().join("no_such_dir").join("blocked.png");
    let readonly_out = dir.path().join("readonly.png");
    std::fs::write(&readonly_out, b"keep")?;
    let orig_perms = std::fs::metadata(&readonly_out)?.permissions();
    let mut perms = orig_perms.clone();
    perms.set_readonly(true);
    std::fs::set_permissions(&readonly_out, perms)?;

    let sandbox_lines = [
        json!({"id": "sb-inspect", "command": "inspect", "args": {"path": sample}}).to_string(),
        json!({"id": "sb-text", "command": "text", "args": {"path": sample, "max_items": 2}}).to_string(),
        "{broken".to_owned(),
        json!({"id": "sb-missing", "command": "inspect", "args": {"path": missing}}).to_string(),
        json!({"id": "sb-bad-parent", "command": "render", "args": {"path": sample, "page": 1, "dpi": 36, "out": bad_parent}}).to_string(),
        json!({"id": "sb-readonly", "command": "render", "args": {"path": sample, "page": 1, "dpi": 36, "out": readonly_out}}).to_string(),
        json!({"id": "sb-render", "command": "render", "args": {"path": sample, "page": 1, "dpi": 36, "out": sandbox_png}}).to_string(),
        json!({"id": "sb-dup", "command": "render", "args": {"path": sample, "page": 1, "dpi": 36, "out": sandbox_png}}).to_string(),
        json!({"id": "sb-overview", "command": "overview", "args": {"path": sample}}).to_string(),
    ];
    let mut sb_child = docsight()
        .args(["--agent", "--sandbox", "batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = sb_child.stdin.take() {
        stdin.write_all(format!("{}\n", sandbox_lines.join("\n")).as_bytes())?;
    }
    let sb_output = sb_child.wait_with_output()?;
    assert!(
        sb_output.status.success(),
        "sandbox batch failed: {}",
        String::from_utf8_lossy(&sb_output.stderr)
    );
    assert!(
        sb_output.stderr.is_empty(),
        "expected clean stderr, got: {}",
        String::from_utf8_lossy(&sb_output.stderr)
    );
    let sb_results: Vec<Value> = std::str::from_utf8(&sb_output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(sb_results.len(), sandbox_lines.len());
    assert_eq!(sb_results[0]["ok"], true);
    assert_eq!(sb_results[1]["ok"], true);
    assert_eq!(sb_results[2]["ok"], false);
    assert_eq!(sb_results[2]["id"], Value::Null);
    assert_eq!(sb_results[3]["ok"], false);
    assert_eq!(sb_results[4]["id"], "sb-bad-parent");
    assert_eq!(sb_results[4]["ok"], false);
    assert_eq!(sb_results[5]["id"], "sb-readonly");
    assert_eq!(sb_results[5]["ok"], false);
    assert_eq!(sb_results[6]["ok"], true);
    assert_eq!(sb_results[7]["id"], "sb-dup");
    assert_eq!(sb_results[7]["ok"], false);
    assert_eq!(sb_results[8]["ok"], true);
    assert_eq!(std::fs::read(&readonly_out)?, b"keep");
    assert!(std::fs::read(&sandbox_png)?.starts_with(b"\x89PNG\r\n\x1a\n"));
    let _ = std::fs::set_permissions(&readonly_out, orig_perms);
    Ok(())
}

fn build_multi_image_docx() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    use zip::write::SimpleFileOptions;
    let mut rels = String::from(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
    );
    let mut drawings = String::new();
    let mut pngs = Vec::new();
    for index in 1..=5_u8 {
        let png = docsight_core::encode_png(1, 1, &[index * 40, 100, 220])?;
        pngs.push(png);
        rels.push_str(&format!(
            r#"<Relationship Id="rIdImg{index}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/img{index}.png"/>"#
        ));
        drawings.push_str(&format!(
            r#"<w:p><w:r><w:drawing><wp:inline><wp:extent cx="914400" cy="457200"/><wp:docPr id="{index}" descr="Panel {index}"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg{index}"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p>"#
        ));
    }
    rels.push_str(
        r#"<Relationship Id="rIdLink" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.org/ref" TargetMode="External"/></Relationships>"#,
    );
    let document = format!(
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Summary</w:t></w:r></w:p><w:p><w:hyperlink r:id="rIdLink"><w:r><w:t>Reference</w:t></w:r></w:hyperlink></w:p><w:tbl><w:tblGrid><w:gridCol w:w="2000"/><w:gridCol w:w="2000"/></w:tblGrid><w:tr><w:tc><w:p><w:r><w:t>Key</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Val</w:t></w:r></w:p></w:tc></w:tr></w:tbl>{drawings}<w:sectPr><w:pgSz w:w="12240" w:h="15840"/></w:sectPr></w:body></w:document>"#
    );
    let styles = r#"<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:pPr><w:outlineLvl w:val="0"/></w:pPr></w:style></w:styles>"#;
    let cursor = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(cursor);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(
        br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/></Types>"#,
    )?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    writer.start_file("word/styles.xml", options)?;
    writer.write_all(styles.as_bytes())?;
    writer.start_file("word/_rels/document.xml.rels", options)?;
    writer.write_all(rels.as_bytes())?;
    for (index, png) in pngs.iter().enumerate() {
        writer.start_file(format!("word/media/img{}.png", index + 1), options)?;
        writer.write_all(png)?;
    }
    writer.start_file("word/embeddings/item.bin", options)?;
    writer.write_all(b"inert")?;
    Ok(writer.finish()?.into_inner())
}

#[test]
fn semantic_only_cli_batch_and_mcp_skip_layout_and_fonts() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let bytes = build_multi_image_docx()?;
    assert!(bytes.len() < 4096, "fixture size {} bytes", bytes.len());
    let doc_path = dir.path().join("multi.docx");
    std::fs::write(&doc_path, &bytes)?;
    let missing_fonts = dir.path().join("missing-fonts");

    let source = docsight_core::DocumentSource::from_bytes(bytes)?;
    let prepared = docsight_render::PreparedDocument::open_with_password(&source, b"")?;
    let rendered = docsight_render::render_prepared(
        &prepared,
        &docsight_render::RenderRequest {
            target: docsight_render::RenderTarget::Page { page: 1 },
            dpi: 72,
        },
        docsight_render::RenderOutputMode::PngAndPixels,
    )?;
    assert!(rendered.has_png());
    let stats = prepared
        .docx_archive_stats()
        .ok_or("missing docx archive stats")?;
    assert_eq!(stats.preflight_count, 1);
    assert_eq!(stats.archive_open_count, 1);
    assert_eq!(stats.media_hashed_count, 5);
    assert_eq!(stats.media_decompressed_count, 10);

    let full_tables_out = docsight()
        .args(["--agent", "tables"])
        .arg(&doc_path)
        .output()?;
    assert!(
        full_tables_out.status.success(),
        "{}",
        String::from_utf8_lossy(&full_tables_out.stderr)
    );
    let full_tables: Value = serde_json::from_slice(&full_tables_out.stdout)?;
    let table_id = full_tables["result"]["tables"][0]["id"]
        .as_str()
        .ok_or("missing table id")?
        .to_owned();
    let full_table_md = docsight()
        .args(["table"])
        .arg(&doc_path)
        .args([&table_id, "--format", "markdown"])
        .output()?;
    assert!(
        full_table_md.status.success(),
        "{}",
        String::from_utf8_lossy(&full_table_md.stderr)
    );
    let full_images_out = docsight()
        .args(["--agent", "images"])
        .arg(&doc_path)
        .output()?;
    assert!(
        full_images_out.status.success(),
        "{}",
        String::from_utf8_lossy(&full_images_out.stderr)
    );
    let full_images: Value = serde_json::from_slice(&full_images_out.stdout)?;
    let full_links_out = docsight()
        .args(["--agent", "links"])
        .arg(&doc_path)
        .output()?;
    assert!(
        full_links_out.status.success(),
        "{}",
        String::from_utf8_lossy(&full_links_out.stderr)
    );
    let full_links: Value = serde_json::from_slice(&full_links_out.stdout)?;
    assert_eq!(full_images["result"]["images"][0]["page"], 1);
    assert_eq!(full_links["result"]["links"][0]["page"], 1);

    let run_no_fonts = |args: &[&str]| -> Result<std::process::Output, std::io::Error> {
        docsight()
            .env("DOCSIGHT_FONT_DIR", &missing_fonts)
            .args(args)
            .output()
    };
    let doc_str = doc_path.to_str().ok_or("invalid path")?;

    let text_out = run_no_fonts(&["--agent", "text", doc_str])?;
    assert!(
        text_out.status.success(),
        "{}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    let outline_out = run_no_fonts(&["--agent", "outline", doc_str])?;
    assert!(
        outline_out.status.success(),
        "{}",
        String::from_utf8_lossy(&outline_out.stderr)
    );
    let tables_out = run_no_fonts(&["--agent", "tables", doc_str, "--semantic-only"])?;
    assert!(
        tables_out.status.success(),
        "{}",
        String::from_utf8_lossy(&tables_out.stderr)
    );
    let tables_json: Value = serde_json::from_slice(&tables_out.stdout)?;
    assert_eq!(tables_json["result"]["geometry_status"], "semantic_only");
    assert!(tables_json["result"]["tables"][0]["page"].is_null());
    assert_eq!(
        tables_json["result"]["tables"][0]["id"],
        full_tables["result"]["tables"][0]["id"]
    );
    assert_eq!(
        tables_json["result"]["page_fidelity"]["authoritative"],
        false
    );
    assert_eq!(
        tables_json["result"]["page_fidelity"]["evidence_status"],
        "evidence_limited"
    );

    let table_md_out = run_no_fonts(&["table", doc_str, &table_id, "--format", "markdown"])?;
    assert!(table_md_out.status.success());
    assert_eq!(table_md_out.stdout, full_table_md.stdout);

    let table_json_out = run_no_fonts(&[
        "--agent",
        "table",
        doc_str,
        &table_id,
        "--format",
        "json",
        "--semantic-only",
    ])?;
    assert!(table_json_out.status.success());
    let table_json: Value = serde_json::from_slice(&table_json_out.stdout)?;
    assert_eq!(table_json["result"]["geometry_status"], "semantic_only");
    assert!(table_json["result"]["cells"][0]["page"].is_null());
    assert!(table_json["result"]["cells"][0]["bbox"].is_null());

    let images_out = run_no_fonts(&["--agent", "images", doc_str, "--semantic-only"])?;
    assert!(images_out.status.success());
    let images_json: Value = serde_json::from_slice(&images_out.stdout)?;
    assert_eq!(images_json["result"]["geometry_status"], "semantic_only");
    assert_eq!(
        images_json["result"]["images"].as_array().map(Vec::len),
        Some(5)
    );
    for idx in 0..5 {
        assert!(images_json["result"]["images"][idx]["page"].is_null());
        assert_eq!(
            images_json["result"]["images"][idx]["id"],
            full_images["result"]["images"][idx]["id"]
        );
    }

    let links_out = run_no_fonts(&["--agent", "links", doc_str, "--semantic-only"])?;
    assert!(links_out.status.success());
    let links_json: Value = serde_json::from_slice(&links_out.stdout)?;
    assert_eq!(links_json["result"]["geometry_status"], "semantic_only");
    assert!(links_json["result"]["links"][0]["page"].is_null());
    assert_eq!(
        links_json["result"]["links"][0]["target"],
        full_links["result"]["links"][0]["target"]
    );

    let batch_lines = [
        json!({"id": "t", "command": "text", "args": {"path": doc_path}}).to_string(),
        json!({"id": "o", "command": "outline", "args": {"path": doc_path}}).to_string(),
        json!({"id": "ts", "command": "tables", "args": {"path": doc_path, "semantic_only": true}}).to_string(),
        json!({"id": "tm", "command": "table", "args": {"path": doc_path, "object": table_id, "format": "markdown"}}).to_string(),
        json!({"id": "tj", "command": "table", "args": {"path": doc_path, "object": table_id, "format": "json", "semantic_only": true}}).to_string(),
        json!({"id": "i", "command": "images", "args": {"path": doc_path, "semantic_only": true}}).to_string(),
        json!({"id": "l", "command": "links", "args": {"path": doc_path, "semantic_only": true}}).to_string(),
    ];
    let mut batch_child = docsight()
        .env("DOCSIGHT_FONT_DIR", &missing_fonts)
        .args(["--agent", "batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = batch_child.stdin.take() {
        stdin.write_all(format!("{}\n", batch_lines.join("\n")).as_bytes())?;
    }
    let batch_output = batch_child.wait_with_output()?;
    assert!(
        batch_output.status.success(),
        "{}",
        String::from_utf8_lossy(&batch_output.stderr)
    );
    let batch_rows: Vec<Value> = std::str::from_utf8(&batch_output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<_>, _>>()?;
    for row in &batch_rows {
        assert_eq!(row["ok"], true, "{row}");
    }
    assert_eq!(batch_rows[2]["result"]["geometry_status"], "semantic_only");
    assert_eq!(batch_rows[4]["result"]["geometry_status"], "semantic_only");
    assert_eq!(batch_rows[5]["result"]["geometry_status"], "semantic_only");
    assert_eq!(batch_rows[6]["result"]["geometry_status"], "semantic_only");

    let tools: Value = serde_json::from_str(include_str!("../src/mcp/tools.json"))?;
    let allowed_tools: Vec<&str> = tools
        .as_array()
        .ok_or("tools array")?
        .iter()
        .filter_map(|t| t["name"].as_str())
        .filter(|name| *name != "create_bundle" && *name != "render_crop")
        .collect();
    let mut policy_file = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(
        policy_file.as_file_mut(),
        &json!({
            "schema": "docsight.mcp-policy/v1",
            "read_roots": [dir.path().canonicalize()?],
            "allowed_tools": allowed_tools
        }),
    )?;
    policy_file.flush()?;
    let mut mcp = docsight()
        .env("DOCSIGHT_FONT_DIR", &missing_fonts)
        .args(["mcp", "--policy"])
        .arg(policy_file.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut mcp_stdin = mcp.stdin.take().ok_or("stdin")?;
    let mut mcp_reader = BufReader::new(mcp.stdout.take().ok_or("stdout")?);
    let mut mcp_stderr = mcp.stderr.take().ok_or("stderr")?;
    let mut send_mcp = |payload: Value| -> Result<(usize, Value), Box<dyn std::error::Error>> {
        let line = payload.to_string();
        mcp_stdin.write_all(line.as_bytes())?;
        mcp_stdin.write_all(b"\n")?;
        mcp_stdin.flush()?;
        let mut response = String::new();
        let read = mcp_reader.read_line(&mut response)?;
        if read == 0 {
            let mut err_text = String::new();
            use std::io::Read as _;
            let _ = mcp_stderr.read_to_string(&mut err_text);
            return Err(format!("MCP server closed stdout; stderr: {err_text}").into());
        }
        Ok((response.len(), serde_json::from_str(&response)?))
    };
    let (list_bytes, list_resp) =
        send_mcp(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))?;
    assert!(
        list_bytes < 32_768,
        "tools/list exceeded 32768 bytes: {list_bytes}"
    );
    let tool_defs = list_resp["result"]["tools"].as_array().ok_or("tools")?;
    for (id, (name, args)) in [
        ("get_text", json!({"path": doc_path})),
        ("get_outline", json!({"path": doc_path})),
        ("list_tables", json!({"path": doc_path, "semantic_only": true})),
        ("get_table", json!({"path": doc_path, "object_id": table_id, "format": "markdown"})),
        ("get_table", json!({"path": doc_path, "object_id": table_id, "format": "json", "semantic_only": true})),
        ("get_images", json!({"path": doc_path, "semantic_only": true})),
        ("get_links", json!({"path": doc_path, "semantic_only": true})),
    ]
    .into_iter()
    .enumerate()
    {
        let (_, resp) = send_mcp(json!({
            "jsonrpc": "2.0",
            "id": id + 2,
            "method": "tools/call",
            "params": {"name": name, "arguments": args}
        }))?;
        assert_eq!(resp["result"]["isError"], false, "{name}: {resp}");
        let structured = &resp["result"]["structuredContent"];
        let schema = tool_defs
            .iter()
            .find(|tool| tool["name"] == name)
            .ok_or(name)?;
        let mut errors = Vec::new();
        validate_schema(&schema["outputSchema"], &schema["outputSchema"], structured, name, &mut errors);
        assert!(errors.is_empty(), "{name}: {}\n{structured}", errors.join("\n"));
    }
    drop(mcp_stdin);
    let _ = mcp.wait()?;

    let mut clean_session = McpSession::start(&[dir.path()], None, false)?;
    let text_resp = clean_session.call(1, "get_text", json!({"path": doc_path}))?;
    assert_eq!(text_resp["result"]["isError"], false, "{text_resp}");
    let default_images = clean_session.call(2, "get_images", json!({"path": doc_path}))?;
    assert_eq!(
        default_images["result"]["isError"], false,
        "{default_images}"
    );
    assert_eq!(
        default_images["result"]["structuredContent"]["images"][0]["page"],
        1
    );
    let sem_images = clean_session.call(
        3,
        "get_images",
        json!({"path": doc_path, "semantic_only": true}),
    )?;
    assert_eq!(sem_images["result"]["isError"], false, "{sem_images}");
    assert!(sem_images["result"]["structuredContent"]["images"][0]["page"].is_null());
    assert_eq!(
        sem_images["result"]["structuredContent"]["geometry_status"],
        "semantic_only"
    );
    Ok(())
}

#[test]
fn batch_render_accepts_dpi_above_600_and_diff_rejects_dpi_below_36()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let pdf = fixture("sample_render.pdf");
    let after = fixture("sample_semantic.pdf");
    let high_dpi_png = dir.path().join("high_dpi.png");
    let lines = [
        json!({
            "id": "render-720",
            "command": "render",
            "args": {"path": pdf, "page": 1, "bbox": "0,0,72,72", "dpi": 720, "out": high_dpi_png}
        })
        .to_string(),
        json!({
            "id": "diff-low-dpi",
            "command": "diff",
            "args": {"before": pdf, "after": after, "visual": true, "dpi": 35, "summary": true}
        })
        .to_string(),
    ];
    let mut child = docsight()
        .args(["--agent", "batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(format!("{}\n", lines.join("\n")).as_bytes())?;
    }
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let rows: Vec<Value> = std::str::from_utf8(&output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], "render-720");
    assert_eq!(rows[0]["ok"], true, "{}", rows[0]);
    assert_eq!(rows[0]["result"]["dpi"], 720);
    assert!(high_dpi_png.is_file());
    assert!(std::fs::read(&high_dpi_png)?.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(rows[1]["id"], "diff-low-dpi");
    assert_eq!(rows[1]["ok"], false, "{}", rows[1]);
    assert_eq!(rows[1]["error"]["code"], "USAGE");
    Ok(())
}
