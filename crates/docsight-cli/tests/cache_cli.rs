mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use support::encrypted_pdf;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn docsight() -> Command {
    Command::new(env!("CARGO_BIN_EXE_docsight"))
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/validation")
        .join(name)
}

fn run(prefix: &[&str], arguments: &[String]) -> Result<Output, Box<dyn std::error::Error>> {
    Ok(docsight().args(prefix).args(arguments).output()?)
}

fn cache_prefix(directory: &Path) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    Ok(vec![
        "--cache-dir".to_owned(),
        directory.to_str().ok_or("cache path")?.to_owned(),
    ])
}

fn with_prefix(prefix: &[String], extra: &[&str]) -> Vec<String> {
    let mut arguments: Vec<String> = extra.iter().map(|value| (*value).to_owned()).collect();
    arguments.extend(prefix.iter().cloned());
    arguments
}

fn agent_json(arguments: &[&str]) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let output = docsight().arg("--agent").args(arguments).output()?;
    assert!(
        output.status.success(),
        "{arguments:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn first_id(value: &serde_json::Value, root: &str) -> Result<String, Box<dyn std::error::Error>> {
    Ok(value["result"][root][0]["id"]
        .as_str()
        .ok_or("fixture object id")?
        .to_owned())
}

fn cache_json(
    directory: &Path,
    action: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let output = docsight()
        .arg("--agent")
        .arg("--cache-dir")
        .arg(directory)
        .args(["cache", action])
        .output()?;
    assert!(
        output.status.success(),
        "cache {action} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn command_matrix(document: &Path) -> Result<Vec<Vec<String>>, Box<dyn std::error::Error>> {
    let path = document.to_str().ok_or("fixture path")?.to_owned();
    let text = agent_json(&["text", &path])?;
    let block = first_id(&text, "blocks")?;
    let phrase: String = text["result"]["blocks"][0]["text"]
        .as_str()
        .ok_or("fixture block text")?
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    let tables = agent_json(&["tables", &path])?;
    let table = first_id(&tables, "tables")?;
    let commands: Vec<Vec<&str>> = vec![
        vec!["inspect", &path],
        vec!["outline", &path],
        vec!["text", &path],
        vec!["tables", &path],
        vec!["table", &path, &table, "--format", "json"],
        vec!["page", &path, "1"],
        vec!["images", &path],
        vec!["links", &path],
        vec!["evidence", &path, &block],
        vec!["coverage", &path],
        vec!["hit", &path, "--page", "1", "--point", "100,80"],
        vec!["query", &path, "heading[level<=2]"],
        vec!["find", &path, "a"],
        vec!["overview", &path],
        vec!["focus", &path, &block],
        vec!["peek", &path, "--page", "1"],
        vec!["context", &path, &block],
        vec!["resolve", &path, "--text", &phrase],
    ];
    Ok(commands
        .into_iter()
        .map(|command| command.into_iter().map(str::to_owned).collect())
        .collect())
}

fn assert_same_output(label: &str, expected: &Output, actual: &Output) {
    assert_eq!(expected.status.code(), actual.status.code(), "{label} exit");
    assert!(
        expected.stdout == actual.stdout,
        "{label} stdout differs:\n{}\n---\n{}",
        String::from_utf8_lossy(&expected.stdout),
        String::from_utf8_lossy(&actual.stdout)
    );
    assert!(
        expected.stderr == actual.stderr,
        "{label} stderr differs:\n{}\n---\n{}",
        String::from_utf8_lossy(&expected.stderr),
        String::from_utf8_lossy(&actual.stderr)
    );
}

#[test]
fn every_cached_command_is_byte_identical_on_miss_and_hit() -> TestResult {
    let capabilities = agent_json(&["capabilities"])?;
    let declared: Vec<&str> = capabilities["result"]["cache"]["applies_to_commands"]
        .as_array()
        .ok_or("cache capability commands")?
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();

    for fixture_name in ["sample_tables.docx", "sample_table_ruled.pdf"] {
        let directory = tempfile::tempdir()?;
        let cache = cache_prefix(&directory.path().join("cache"))?;
        let matrix = command_matrix(&fixture(fixture_name))?;
        let mut covered: Vec<&str> = matrix.iter().map(|command| command[0].as_str()).collect();
        covered.extend(["render", "crop", "bundle", "diff"]);
        assert_eq!(
            covered, declared,
            "the matrix must cover every cached command"
        );

        for command in &matrix {
            for mode in [&["--agent"][..], &[][..]] {
                let label = format!("{fixture_name} {mode:?} {command:?}");
                let plain = run(mode, command)?;
                assert_eq!(plain.status.code(), Some(0), "{label}");
                let first = run(
                    mode,
                    &with_prefix(
                        &cache,
                        &command.iter().map(String::as_str).collect::<Vec<_>>(),
                    ),
                )?;
                let second = run(
                    mode,
                    &with_prefix(
                        &cache,
                        &command.iter().map(String::as_str).collect::<Vec<_>>(),
                    ),
                )?;
                assert_same_output(&format!("{label} first cached run"), &plain, &first);
                assert_same_output(&format!("{label} cache hit"), &plain, &second);
            }
        }
        let stats = cache_json(&directory.path().join("cache"), "stats")?;
        assert_eq!(stats["result"]["stats"]["entries"], 1, "{fixture_name}");
        assert_eq!(stats["result"]["stats"]["current_engine_entries"], 1);
        assert_eq!(stats["result"]["stats"]["temporary_files"], 0);
    }
    Ok(())
}

#[test]
fn sandboxed_runs_share_the_parent_owned_cache() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("cache");
    let document = fixture("sample_features.docx");
    let plain = docsight()
        .args(["--agent", "text"])
        .arg(&document)
        .output()?;
    assert!(plain.status.success());

    let temporary = directory.path().join("tmp");
    std::fs::create_dir_all(&temporary)?;
    let sandboxed = |cache: &Path| -> Result<Output, Box<dyn std::error::Error>> {
        let mut command = docsight();
        for variable in ["TMPDIR", "TMP", "TEMP"] {
            command.env(variable, &temporary);
        }
        Ok(command
            .args(["--agent", "--sandbox", "--cache-dir"])
            .arg(cache)
            .arg("text")
            .arg(&document)
            .output()?)
    };
    let miss = sandboxed(&cache_dir)?;
    assert_same_output("sandbox miss", &plain, &miss);
    assert_eq!(
        cache_json(&cache_dir, "stats")?["result"]["stats"]["entries"],
        1,
        "the parent must commit the worker result"
    );
    let hit = sandboxed(&cache_dir)?;
    assert_same_output("sandbox hit", &plain, &hit);
    let inline_flags = docsight()
        .args(["--agent", "--sandbox"])
        .arg(format!(
            "--cache-dir={}",
            cache_dir.to_str().ok_or("cache path")?
        ))
        .args(["--cache-max-entries=8", "--cache-max-bytes=16mb", "text"])
        .arg(&document)
        .output()?;
    assert_same_output("sandbox hit with inline cache flags", &plain, &inline_flags);
    let unsandboxed_hit = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .arg("text")
        .arg(&document)
        .output()?;
    assert_same_output("unsandboxed hit on sandbox entry", &plain, &unsandboxed_hit);

    let verify = cache_json(&cache_dir, "verify")?;
    assert_eq!(verify["result"]["verify"]["checked"], 1);
    assert_eq!(verify["result"]["verify"]["valid"], 1);
    assert_eq!(verify["result"]["stats"]["sandbox_worker_entries"], 1);
    assert_eq!(verify["result"]["stats"]["in_process_entries"], 0);
    let leaked = std::fs::read_dir(&temporary)?.count();
    assert_eq!(leaked, 0, "handoff directories must be removed");
    Ok(())
}

#[test]
fn sandbox_cache_does_not_hide_source_open_failures() -> TestResult {
    let directory = tempfile::tempdir()?;
    let output = docsight()
        .args(["--agent", "--sandbox", "--cache-dir"])
        .arg(directory.path().join("cache"))
        .args(["text", "missing-document.docx"])
        .output()?;
    assert_eq!(output.status.code(), Some(40));
    assert!(output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr)?;
    assert_eq!(error["error"]["code"], "IO_ERROR");
    Ok(())
}

#[test]
fn corrupted_entries_are_quarantined_in_direct_and_sandboxed_runs() -> TestResult {
    for sandbox in [false, true] {
        let directory = tempfile::tempdir()?;
        let cache_dir = directory.path().join("cache");
        let document = fixture("sample_headings.docx");
        let plain = docsight()
            .args(["--agent", "outline"])
            .arg(&document)
            .output()?;
        let invoke = |extra: &[&str]| -> Result<Output, Box<dyn std::error::Error>> {
            let mut command = docsight();
            command.args(extra);
            if sandbox {
                command.arg("--sandbox");
            }
            Ok(command
                .arg("--cache-dir")
                .arg(&cache_dir)
                .arg("outline")
                .arg(&document)
                .output()?)
        };
        assert_same_output("populate", &plain, &invoke(&["--agent"])?);

        let entries = cache_dir.join("v1").join("entries");
        let entry = std::fs::read_dir(&entries)?
            .next()
            .ok_or("cache entry")??
            .path();
        let mut bytes = std::fs::read(&entry)?;
        let last = bytes.len() - 2;
        bytes[last] ^= 0x20;
        std::fs::write(&entry, &bytes)?;

        let human = invoke(&[])?;
        assert!(human.status.success());
        let stderr = String::from_utf8(human.stderr)?;
        assert!(
            stderr.starts_with("CACHE_ENTRY_QUARANTINED: ") && stderr.contains("(payload_digest)"),
            "sandbox={sandbox}: {stderr}"
        );
        let human_plain = docsight().arg("outline").arg(&document).output()?;
        assert_eq!(human.stdout, human_plain.stdout);

        let quarantine: Vec<String> = std::fs::read_dir(cache_dir.join("v1").join("quarantine"))?
            .filter_map(Result::ok)
            .map(|item| item.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(quarantine.len(), 1);
        assert!(quarantine[0].ends_with(".payload_digest.dscz"));

        let repaired = invoke(&["--agent"])?;
        assert_same_output("hit after reparse", &plain, &repaired);
        let verify = cache_json(&cache_dir, "verify")?;
        assert_eq!(verify["result"]["verify"]["valid"], 1);
        assert_eq!(verify["result"]["stats"]["quarantined_files"], 1);
    }
    Ok(())
}

#[test]
fn verify_reports_structured_quarantine_records() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("cache");
    let document = fixture("sample_semantic.pdf");
    let populate = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .arg("text")
        .arg(&document)
        .output()?;
    assert!(populate.status.success());
    let entry = std::fs::read_dir(cache_dir.join("v1").join("entries"))?
        .next()
        .ok_or("cache entry")??
        .path();
    std::fs::write(&entry, b"invalid-binary-header")?;

    let verify = cache_json(&cache_dir, "verify")?;
    let records = verify["result"]["verify"]["quarantined"]
        .as_array()
        .ok_or("quarantine records")?;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["reason"], "invalid_header");
    assert_eq!(verify["result"]["verify"]["checked"], 1);
    assert_eq!(verify["result"]["verify"]["valid"], 0);
    assert_eq!(verify["result"]["stats"]["entries"], 0);

    let human = docsight()
        .arg("--cache-dir")
        .arg(&cache_dir)
        .args(["cache", "prune"])
        .output()?;
    assert!(human.status.success());
    assert!(String::from_utf8(human.stdout)?.contains("removed_quarantined_files  1"));
    let stats = cache_json(&cache_dir, "stats")?;
    assert_eq!(stats["result"]["stats"]["quarantined_files"], 0);
    Ok(())
}

#[test]
fn changing_the_document_or_engine_invalidates_the_entry() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("cache");
    let document = directory.path().join("document.docx");
    std::fs::copy(fixture("sample_headings.docx"), &document)?;

    let cached_text = |executable: &Path| -> Result<Output, Box<dyn std::error::Error>> {
        let mut attempts = 0;
        loop {
            let result = Command::new(executable)
                .args(["--agent", "--cache-dir"])
                .arg(&cache_dir)
                .arg("text")
                .arg(&document)
                .output();
            match result {
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 100 =>
                {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                result => return Ok(result?),
            }
        }
    };
    let engine = PathBuf::from(env!("CARGO_BIN_EXE_docsight"));
    let first = cached_text(&engine)?;
    assert!(first.status.success());

    std::fs::copy(fixture("sample_tables.docx"), &document)?;
    let replaced = cached_text(&engine)?;
    let plain = docsight()
        .args(["--agent", "text"])
        .arg(&document)
        .output()?;
    assert_same_output("replaced document", &plain, &replaced);
    assert_ne!(first.stdout, replaced.stdout);
    assert_eq!(
        cache_json(&cache_dir, "stats")?["result"]["stats"]["entries"],
        2
    );

    let other_engine = directory
        .path()
        .join(engine.file_name().ok_or("engine name")?);
    let mut bytes = std::fs::read(&engine)?;
    bytes.extend_from_slice(b"docsight-cache-engine-identity-test");
    std::fs::write(&other_engine, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&other_engine, std::fs::Permissions::from_mode(0o755))?;
    }
    let other = cached_text(&other_engine)?;
    assert_same_output("other engine", &plain, &other);
    let stats = cache_json(&cache_dir, "stats")?;
    assert_eq!(stats["result"]["stats"]["entries"], 3);
    assert_eq!(stats["result"]["stats"]["current_engine_entries"], 2);
    assert_eq!(stats["result"]["stats"]["other_engine_entries"], 1);

    let prune = cache_json(&cache_dir, "prune")?;
    assert_eq!(prune["result"]["prune"]["removed_other_engine_entries"], 1);
    assert_eq!(prune["result"]["stats"]["entries"], 2);
    let clear = cache_json(&cache_dir, "clear")?;
    assert_eq!(clear["result"]["clear"]["removed_entries"], 2);
    assert_eq!(clear["result"]["stats"]["entries"], 0);
    Ok(())
}

#[test]
fn failed_parses_are_not_cached() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("cache");
    let pdf = directory.path().join("protected.pdf");
    std::fs::write(&pdf, encrypted_pdf::build(b"test-only-password"))?;

    let plain = docsight().args(["--agent", "text"]).arg(&pdf).output()?;
    let cached = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .arg("text")
        .arg(&pdf)
        .output()?;
    assert_eq!(plain.status.code(), Some(12));
    assert_same_output("encrypted", &plain, &cached);
    assert_eq!(
        cache_json(&cache_dir, "stats")?["result"]["stats"]["entries"],
        0
    );
    Ok(())
}

#[test]
fn limits_evict_least_recently_used_entries() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("cache");
    for name in [
        "sample_headings.docx",
        "sample_tables.docx",
        "sample_features.docx",
    ] {
        let output = docsight()
            .args(["--agent", "--cache-max-entries", "2", "--cache-dir"])
            .arg(&cache_dir)
            .arg("outline")
            .arg(fixture(name))
            .output()?;
        assert!(output.status.success());
    }
    let stats = cache_json(&cache_dir, "stats")?;
    assert_eq!(stats["result"]["stats"]["entries"], 2);

    let tiny = docsight()
        .args(["--agent", "--cache-max-bytes", "64", "--cache-dir"])
        .arg(directory.path().join("tiny"))
        .arg("outline")
        .arg(fixture("sample_headings.docx"))
        .output()?;
    assert!(tiny.status.success());
    assert_eq!(
        cache_json(&directory.path().join("tiny"), "stats")?["result"]["stats"]["entries"],
        0,
        "entries larger than the byte limit are not stored"
    );
    Ok(())
}

#[test]
fn concurrent_processes_converge_on_one_valid_entry() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("cache");
    let document = fixture("sample_table_ruled.pdf");
    let plain = docsight()
        .args(["--agent", "tables"])
        .arg(&document)
        .output()?;
    let children = (0..8)
        .map(|index| {
            let mut command = docsight();
            command.arg("--agent");
            if index % 2 == 1 {
                command.arg("--sandbox");
            }
            command
                .arg("--cache-dir")
                .arg(&cache_dir)
                .arg("tables")
                .arg(&document)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
        })
        .collect::<Result<Vec<_>, _>>()?;
    for child in children {
        let output = child.wait_with_output()?;
        assert_same_output("concurrent", &plain, &output);
    }
    let verify = cache_json(&cache_dir, "verify")?;
    assert_eq!(verify["result"]["verify"]["checked"], 1);
    assert_eq!(verify["result"]["verify"]["valid"], 1);
    assert_eq!(verify["result"]["stats"]["temporary_files"], 0);
    assert_eq!(verify["result"]["stats"]["quarantined_files"], 0);
    Ok(())
}

#[test]
fn cache_arguments_outside_the_contract_are_rejected() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("cache");
    let cache = cache_dir.to_str().ok_or("cache path")?;
    let document = fixture("sample_headings.docx");
    let document = document.to_str().ok_or("fixture path")?;
    let password = directory.path().join("password.txt");
    std::fs::write(&password, b"secret\n")?;
    let password = password.to_str().ok_or("password path")?;
    let out = directory.path().join("page.png");
    let out = out.to_str().ok_or("output path")?;
    let key_file = directory.path().join("cache.key");
    std::fs::write(&key_file, b"cache-passphrase\n")?;
    let key_file = key_file.to_str().ok_or("key path")?;

    let cases: Vec<(Vec<&str>, &str)> = vec![
        (
            vec!["--cache-max-bytes", "1mb", "text", document],
            "require --cache-dir",
        ),
        (
            vec!["--cache-max-entries", "3", "text", document],
            "require --cache-dir",
        ),
        (
            vec!["--cache-key-file", key_file, "text", document],
            "--cache-key-file requires --cache-dir",
        ),
        (
            vec!["cache", "stats"],
            "cache maintenance requires --cache-dir",
        ),
        (
            vec!["--cache-dir", cache, "fingerprint", document],
            "applies only to commands that load the document IR or cache artifacts",
        ),
        (
            vec![
                "--cache-dir",
                cache,
                "--password-file",
                password,
                "render",
                document,
                "--page",
                "1",
                "--out",
                out,
            ],
            "decrypted document content is never persisted",
        ),
        (
            vec![
                "--cache-dir",
                cache,
                "--password-file",
                password,
                "text",
                document,
            ],
            "decrypted document content is never persisted",
        ),
        (
            vec![
                "--cache-dir",
                cache,
                "--password-before-file",
                password,
                "text",
                document,
            ],
            "password files",
        ),
        (
            vec!["--sandbox", "--cache-dir", cache, "cache", "stats"],
            "cannot run with --sandbox",
        ),
        (
            vec!["--cache-dir", cache, "--max-items", "1", "cache", "stats"],
            "machine-output limits",
        ),
        (
            vec![
                "--cache-dir",
                cache,
                "--cache-max-entries",
                "0",
                "text",
                document,
            ],
            "cache limits must be greater than zero",
        ),
    ];
    for (arguments, message) in cases {
        let output = docsight().arg("--agent").args(&arguments).output()?;
        assert_eq!(output.status.code(), Some(2), "{arguments:?}");
        assert!(output.stdout.is_empty());
        let error: serde_json::Value = serde_json::from_slice(&output.stderr)?;
        assert_eq!(error["error"]["code"], "USAGE");
        assert!(
            error["error"]["message"]
                .as_str()
                .is_some_and(|text| text.contains(message)),
            "{arguments:?}: {error}"
        );
    }

    for sandbox in [false, true] {
        let mut command = docsight();
        command
            .env("DOCSIGHT_CACHE_HANDOFF_DIR", directory.path())
            .arg("--agent");
        if sandbox {
            command.arg("--sandbox");
        }
        let reserved = command.args(["text", document]).output()?;
        assert_eq!(reserved.status.code(), Some(2), "sandbox={sandbox}");
        assert!(reserved.stdout.is_empty());
        assert!(String::from_utf8(reserved.stderr)?.contains("reserved for sandbox workers"));

        let mut artifact_env = docsight();
        artifact_env
            .env("DOCSIGHT_SANDBOX_ARTIFACT_CACHE", "1")
            .arg("--agent");
        if sandbox {
            artifact_env.arg("--sandbox");
        }
        let reserved_artifact = artifact_env.args(["text", document]).output()?;
        assert_eq!(
            reserved_artifact.status.code(),
            Some(2),
            "artifact env sandbox={sandbox}"
        );
        assert!(reserved_artifact.stdout.is_empty());
        assert!(
            String::from_utf8(reserved_artifact.stderr)?.contains("reserved for sandbox workers")
        );
    }

    let file_as_cache = directory.path().join("not-a-directory");
    std::fs::write(&file_as_cache, b"")?;
    let output = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&file_as_cache)
        .args(["text", document])
        .output()?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn cache_reports_match_the_published_schema() -> TestResult {
    let schema: serde_json::Value = serde_json::from_slice(&std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../schemas/v2/cache-result.json"),
    )?)?;
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("cache");
    let populate = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .arg("inspect")
        .arg(fixture("sample_headings.docx"))
        .output()?;
    assert!(populate.status.success());

    for action in ["stats", "verify", "prune", "clear"] {
        let envelope = cache_json(&cache_dir, action)?;
        assert_eq!(envelope["schema"], "docsight.agent/v2");
        let result = envelope["result"].as_object().ok_or("cache result")?;
        assert_eq!(result["action"], action);
        assert_eq!(result["layout"], "docsight.cache/v1");
        let properties = schema["properties"]
            .as_object()
            .ok_or("schema properties")?;
        for key in result.keys() {
            assert!(properties.contains_key(key), "{action}: unexpected {key}");
            let expected: Vec<&str> = properties[key]["required"]
                .as_array()
                .map(|fields| {
                    fields
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .collect()
                })
                .unwrap_or_default();
            if let Some(object) = result[key].as_object() {
                let mut actual: Vec<&str> = object.keys().map(String::as_str).collect();
                let mut expected = expected;
                actual.sort_unstable();
                expected.sort_unstable();
                assert_eq!(actual, expected, "{action}: {key}");
            }
        }
        for required in schema["required"].as_array().ok_or("schema required")? {
            assert!(result.contains_key(required.as_str().ok_or("required key")?));
        }
        if action != "stats" {
            assert!(result.contains_key(action));
        }

        let ndjson = docsight()
            .args(["--agent", "--ndjson", "--cache-dir"])
            .arg(&cache_dir)
            .args(["cache", action])
            .output()?;
        assert!(ndjson.status.success());
        let records = ndjson
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(serde_json::from_slice)
            .collect::<Result<Vec<serde_json::Value>, _>>()?;
        let types: Vec<&str> = records
            .iter()
            .filter_map(|record| record["type"].as_str())
            .collect();
        assert_eq!(types, ["meta", "cache", "done"]);
    }

    let capabilities = agent_json(&["capabilities"])?;
    let cache = &capabilities["result"]["cache"];
    assert_eq!(cache["flag"], "--cache-dir");
    assert_eq!(cache["key_file_flag"], "--cache-key-file");
    assert_eq!(cache["artifact"], "document-ir-and-artifacts");
    assert_eq!(
        cache["artifact_buckets"],
        serde_json::json!(["raster", "crop", "trace", "bundle", "diff"])
    );
    assert_eq!(cache["encryption"], "chacha20-poly1305-pbkdf2-hmac-sha256");
    assert_eq!(cache["agent_default"], false);
    assert_eq!(cache["sandbox_behavior"], "parent_process_owns_cache");
    assert_eq!(cache["password_file_behavior"], "require_cache_key_file");
    assert_eq!(cache["output_identity"], "byte_identical");
    let command = capabilities["result"]["commands"]
        .as_array()
        .ok_or("commands")?
        .iter()
        .find(|command| command["name"] == "cache")
        .ok_or("cache command capability")?;
    assert_eq!(
        command["result_schema"],
        "https://docsight.dev/schemas/v2/cache-result.json"
    );
    Ok(())
}

fn entry_file(cache_dir: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    Ok(std::fs::read_dir(cache_dir.join("v1").join("entries"))?
        .next()
        .ok_or("cache entry")??
        .path())
}

/// Rewrites the payload of an entry and repairs the header digest, so the entry passes the
/// parent's integrity check and is only rejected when the worker decodes it.
fn forge_entry_payload(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    use flate2::Compression;
    use flate2::read::ZlibDecoder;
    use flate2::write::ZlibEncoder;
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};

    let bytes = std::fs::read(path)?;
    let header_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    let header_end = 12 + header_len;
    let mut header = bytes[12..header_end].to_vec();
    let mut decoder = ZlibDecoder::new(&bytes[header_end..]);
    let mut raw = Vec::new();
    decoder.read_to_end(&mut raw)?;
    let mut payload: serde_json::Value = serde_json::from_slice(&raw)?;
    payload["sha256"] = serde_json::json!("0".repeat(64));
    let new_raw = serde_json::to_vec(&payload)?;
    let new_raw_sha: [u8; 32] = Sha256::digest(&new_raw).into();
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(3));
    encoder.write_all(&new_raw)?;
    let new_compressed = encoder.finish()?;
    let new_compressed_sha: [u8; 32] = Sha256::digest(&new_compressed).into();

    let tail = header.len() - (8 + 8 + 32 + 32);
    header[tail..tail + 8].copy_from_slice(&(new_raw.len() as u64).to_be_bytes());
    header[tail + 8..tail + 16].copy_from_slice(&(new_compressed.len() as u64).to_be_bytes());
    header[tail + 16..tail + 48].copy_from_slice(&new_raw_sha);
    header[tail + 48..tail + 80].copy_from_slice(&new_compressed_sha);

    let mut forged = Vec::new();
    forged.extend_from_slice(&bytes[..12]);
    forged.extend_from_slice(&header);
    forged.extend_from_slice(&new_compressed);
    std::fs::write(path, forged)?;
    Ok(())
}

#[test]
fn an_entry_the_worker_rejects_is_revalidated_by_the_parent() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("cache");
    let document = fixture("sample_headings.docx");
    let plain = docsight()
        .args(["--agent", "outline"])
        .arg(&document)
        .output()?;
    assert!(plain.status.success());

    let sandboxed = || -> Result<Output, Box<dyn std::error::Error>> {
        Ok(docsight()
            .args(["--agent", "--sandbox", "--cache-dir"])
            .arg(&cache_dir)
            .arg("outline")
            .arg(&document)
            .output()?)
    };
    assert_same_output("populate", &plain, &sandboxed()?);
    forge_entry_payload(&entry_file(&cache_dir)?)?;

    assert_same_output("forged entry", &plain, &sandboxed()?);
    let verify = cache_json(&cache_dir, "verify")?;
    assert_eq!(verify["result"]["verify"]["valid"], 1);
    assert_eq!(verify["result"]["stats"]["quarantined_files"], 1);
    let quarantined: Vec<String> = std::fs::read_dir(cache_dir.join("v1").join("quarantine"))?
        .filter_map(Result::ok)
        .map(|item| item.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        quarantined[0].ends_with(".document_identity.dscz"),
        "{quarantined:?}"
    );
    assert_same_output("hit after reparse", &plain, &sandboxed()?);
    Ok(())
}

#[test]
fn a_cache_that_cannot_be_written_fails_explicitly() -> TestResult {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir()?;
        let cache_dir = directory.path().join("cache");
        let document = fixture("sample_headings.docx");
        let plain = docsight()
            .args(["--agent", "outline"])
            .arg(&document)
            .output()?;
        let populate = docsight()
            .args(["--agent", "--cache-dir"])
            .arg(&cache_dir)
            .arg("outline")
            .arg(fixture("sample_tables.docx"))
            .output()?;
        assert!(populate.status.success());

        let entries = cache_dir.join("v1").join("entries");
        std::fs::set_permissions(&entries, std::fs::Permissions::from_mode(0o500))?;
        if std::fs::write(entries.join("probe"), b"").is_ok() {
            return Ok(());
        }
        let blocked = docsight()
            .args(["--agent", "--cache-dir"])
            .arg(&cache_dir)
            .arg("outline")
            .arg(&document)
            .output()?;
        assert_eq!(blocked.status.code(), Some(40));
        assert!(blocked.stdout.is_empty());
        let error: serde_json::Value = serde_json::from_slice(&blocked.stderr)?;
        assert_eq!(error["error"]["code"], "IO_ERROR");

        let hit = docsight()
            .args(["--agent", "--cache-dir"])
            .arg(&cache_dir)
            .arg("outline")
            .arg(fixture("sample_tables.docx"))
            .output()?;
        assert!(hit.status.success(), "a stored entry stays readable");
        std::fs::set_permissions(&entries, std::fs::Permissions::from_mode(0o700))?;
        assert_same_output(
            "after restoring permissions",
            &plain,
            &docsight()
                .args(["--agent", "--cache-dir"])
                .arg(&cache_dir)
                .arg("outline")
                .arg(&document)
                .output()?,
        );
    }
    Ok(())
}

#[test]
fn killing_the_process_never_publishes_a_partial_entry() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("cache");
    let document = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/validation/sample_report.docx");
    let plain = docsight()
        .args(["--agent", "text"])
        .arg(&document)
        .output()?;
    assert!(plain.status.success());

    for step in 0..40 {
        let mut child = docsight()
            .args(["--agent", "--cache-dir"])
            .arg(&cache_dir)
            .arg("text")
            .arg(&document)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        std::thread::sleep(std::time::Duration::from_millis(step * 5));
        let killed = child.kill().is_ok();
        let output = child.wait_with_output()?;
        if !killed || output.status.success() {
            assert_same_output("uninterrupted run", &plain, &output);
        }
        let verify = cache_json(&cache_dir, "verify")?;
        assert!(
            verify["result"]["verify"]["quarantined"]
                .as_array()
                .is_some_and(Vec::is_empty),
            "step {step}: {verify}"
        );
        assert_same_output(
            "after an interrupted run",
            &plain,
            &docsight()
                .args(["--agent", "--cache-dir"])
                .arg(&cache_dir)
                .arg("text")
                .arg(&document)
                .output()?,
        );
    }
    let stats = cache_json(&cache_dir, "stats")?;
    assert_eq!(stats["result"]["stats"]["entries"], 1);
    assert_eq!(stats["result"]["stats"]["temporary_files"], 0);
    Ok(())
}

fn collect_dir_files(root: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for item in std::fs::read_dir(root)? {
        let path = item?.path();
        if path.is_dir() {
            collect_dir_files(&path, out)?;
        } else if path.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn clear_path_if_exists(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        std::fs::remove_dir_all(path)?;
    } else if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

type DirSnapshot = Vec<(String, Vec<u8>)>;
type ArtifactCase<'a> = (&'a str, Vec<&'a str>, Vec<&'a Path>, Option<&'a Path>);

fn snapshot_dir_files(root: &Path) -> Result<DirSnapshot, Box<dyn std::error::Error>> {
    let mut entries = Vec::new();
    for item in std::fs::read_dir(root)? {
        let item = item?;
        let name = item.file_name().to_string_lossy().into_owned();
        entries.push((name, std::fs::read(item.path())?));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(entries)
}

#[test]
fn artifact_commands_are_byte_identical_on_miss_hit_and_sandbox() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("cache");
    let doc = fixture("sample_headings.docx");
    let doc_text = doc.to_str().ok_or("doc path")?;
    let doc_after = fixture("sample_tables.docx");
    let doc_after_text = doc_after.to_str().ok_or("doc after path")?;
    let out_file = directory.path().join("out.bin");
    let out_text = out_file.to_str().ok_or("out path")?;
    let trace_file = directory.path().join("trace.zip");
    let trace_text = trace_file.to_str().ok_or("trace path")?;
    let diff_dir = directory.path().join("diff-visual");
    let diff_dir_text = diff_dir.to_str().ok_or("diff dir path")?;

    let cases: Vec<ArtifactCase<'_>> = vec![
        (
            "render-png",
            vec![
                "render", doc_text, "--page", "1", "--dpi", "72", "--out", out_text,
            ],
            vec![out_file.as_path()],
            None,
        ),
        (
            "render-svg-overlay",
            vec![
                "render",
                doc_text,
                "--page",
                "1",
                "--format",
                "svg",
                "--debug-boxes",
                "--labels",
                "--out",
                out_text,
            ],
            vec![out_file.as_path()],
            None,
        ),
        (
            "render-trace",
            vec![
                "render", doc_text, "--page", "1", "--dpi", "72", "--out", out_text, "--trace",
                trace_text,
            ],
            vec![out_file.as_path(), trace_file.as_path()],
            None,
        ),
        (
            "crop",
            vec![
                "crop",
                doc_text,
                "--page",
                "1",
                "--bbox",
                "0,0,200,100",
                "--dpi",
                "72",
                "--out",
                out_text,
            ],
            vec![out_file.as_path()],
            None,
        ),
        (
            "bundle",
            vec![
                "bundle",
                doc_text,
                "--page",
                "1",
                "--dpi",
                "72",
                "--include-crop",
                "--out",
                out_text,
            ],
            vec![out_file.as_path()],
            None,
        ),
        (
            "diff-semantic",
            vec!["diff", doc_text, doc_after_text],
            vec![],
            None,
        ),
        (
            "diff-visual-dir",
            vec![
                "diff",
                doc_text,
                doc_after_text,
                "--visual",
                "--visual-heatmap",
                "--blink-gif",
                "--dpi",
                "36",
                "--threshold",
                "8",
                "--out-dir",
                diff_dir_text,
            ],
            vec![],
            Some(diff_dir.as_path()),
        ),
    ];

    for (label, args, files, dir_out) in cases {
        let reset = || -> std::io::Result<()> {
            for file in &files {
                clear_path_if_exists(file)?;
            }
            if let Some(dir) = dir_out {
                clear_path_if_exists(dir)?;
            }
            Ok(())
        };

        reset()?;
        let plain = docsight().arg("--agent").args(&args).output()?;
        assert!(
            plain.status.success(),
            "{label} plain failed: {}",
            String::from_utf8_lossy(&plain.stderr)
        );
        let plain_files: Vec<Vec<u8>> =
            files.iter().map(std::fs::read).collect::<Result<_, _>>()?;
        let plain_dir = dir_out.map(snapshot_dir_files).transpose()?;

        for run_label in ["miss", "hit", "sandbox-hit"] {
            reset()?;
            let mut cmd = docsight();
            cmd.arg("--agent");
            if run_label == "sandbox-hit" {
                cmd.arg("--sandbox");
            }
            let out = cmd
                .arg("--cache-dir")
                .arg(&cache_dir)
                .args(&args)
                .output()?;
            assert_same_output(&format!("{label} {run_label}"), &plain, &out);
            let actual_files: Vec<Vec<u8>> =
                files.iter().map(std::fs::read).collect::<Result<_, _>>()?;
            assert_eq!(actual_files, plain_files, "{label} {run_label} files");
            let actual_dir = dir_out.map(snapshot_dir_files).transpose()?;
            assert_eq!(actual_dir, plain_dir, "{label} {run_label} dir");
        }
    }

    let stats = cache_json(&cache_dir, "stats")?;
    let s = &stats["result"]["stats"];
    assert_eq!(s["encrypted"], false);
    assert_eq!(s["entries"], 0);
    assert!(s["artifact_entries"].as_u64().unwrap_or(0) >= 7, "{stats}");
    assert_eq!(s["temporary_files"], 0);
    Ok(())
}

#[test]
fn sandbox_artifact_cache_populates_on_miss_and_reuses_on_hit() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("sandbox-cache");
    let doc = fixture("sample_headings.docx");
    let doc_text = doc.to_str().ok_or("doc path")?;
    let out_file = directory.path().join("page.png");
    let out_text = out_file.to_str().ok_or("out path")?;
    let trace_file = directory.path().join("trace.zip");
    let trace_text = trace_file.to_str().ok_or("trace path")?;

    let args = [
        "render", doc_text, "--page", "1", "--dpi", "72", "--out", out_text, "--trace", trace_text,
    ];
    let plain = docsight().arg("--agent").args(args).output()?;
    assert!(plain.status.success());
    let plain_png = std::fs::read(&out_file)?;
    let plain_trace = std::fs::read(&trace_file)?;

    clear_path_if_exists(&out_file)?;
    clear_path_if_exists(&trace_file)?;
    let sandbox_miss = docsight()
        .args(["--agent", "--sandbox", "--cache-dir"])
        .arg(&cache_dir)
        .args(args)
        .output()?;
    assert_same_output("sandbox artifact miss", &plain, &sandbox_miss);
    assert_eq!(std::fs::read(&out_file)?, plain_png);
    assert_eq!(std::fs::read(&trace_file)?, plain_trace);
    let stats = cache_json(&cache_dir, "stats")?;
    assert_eq!(stats["result"]["stats"]["artifact_entries"], 2);

    clear_path_if_exists(&out_file)?;
    clear_path_if_exists(&trace_file)?;
    let sandbox_hit = docsight()
        .args(["--agent", "--sandbox", "--cache-dir"])
        .arg(&cache_dir)
        .args(args)
        .output()?;
    assert_same_output("sandbox artifact hit", &plain, &sandbox_hit);
    assert_eq!(std::fs::read(&out_file)?, plain_png);
    assert_eq!(std::fs::read(&trace_file)?, plain_trace);
    Ok(())
}

#[test]
fn artifact_cache_isolates_options_and_diff_flags() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("iso-cache");
    let doc = fixture("sample_headings.docx");
    let doc_text = doc.to_str().ok_or("doc path")?;
    let doc_after = fixture("sample_tables.docx");
    let doc_after_text = doc_after.to_str().ok_or("doc after path")?;
    let out_file = directory.path().join("crop.bin");
    let out_text = out_file.to_str().ok_or("out path")?;
    let diff_dir = directory.path().join("diff-out");
    let diff_dir_text = diff_dir.to_str().ok_or("diff dir path")?;

    let c72 = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .args([
            "crop",
            doc_text,
            "--page",
            "1",
            "--bbox",
            "0,0,150,80",
            "--dpi",
            "72",
            "--out",
            out_text,
        ])
        .output()?;
    assert!(c72.status.success());
    let b72 = std::fs::read(&out_file)?;

    clear_path_if_exists(&out_file)?;
    let c144 = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .args([
            "crop",
            doc_text,
            "--page",
            "1",
            "--bbox",
            "0,0,150,80",
            "--dpi",
            "144",
            "--out",
            out_text,
        ])
        .output()?;
    assert!(c144.status.success());
    let b144 = std::fs::read(&out_file)?;
    assert_ne!(b72, b144);

    let d_t8 = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .args([
            "diff",
            doc_text,
            doc_after_text,
            "--visual",
            "--dpi",
            "36",
            "--threshold",
            "8",
        ])
        .output()?;
    assert!(d_t8.status.success());

    let d_t16 = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .args([
            "diff",
            doc_text,
            doc_after_text,
            "--visual",
            "--dpi",
            "36",
            "--threshold",
            "16",
        ])
        .output()?;
    assert!(d_t16.status.success());

    let d_t8_dir = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .args([
            "diff",
            doc_text,
            doc_after_text,
            "--visual",
            "--dpi",
            "36",
            "--threshold",
            "8",
            "--out-dir",
            diff_dir_text,
        ])
        .output()?;
    assert!(d_t8_dir.status.success());
    assert!(diff_dir.is_dir());
    assert!(std::fs::read_dir(&diff_dir)?.count() > 0);

    let plain_summary = docsight()
        .args(["diff", doc_text, doc_after_text, "--summary"])
        .output()?;
    let cached_summary = docsight()
        .args(["--cache-dir"])
        .arg(&cache_dir)
        .args(["diff", doc_text, doc_after_text, "--summary"])
        .output()?;
    assert_same_output("diff summary", &plain_summary, &cached_summary);

    let stats = cache_json(&cache_dir, "stats")?;
    assert_eq!(stats["result"]["stats"]["artifact_entries"], 6);
    Ok(())
}

#[test]
fn encrypted_cache_protects_ir_artifacts_and_password_pdfs() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("enc-cache");
    let plain_cache_dir = directory.path().join("plain-cache");
    let pdf_password = b"pdf-pass-open-9";
    let wrong_pdf_password = b"pdf-pass-wrong";
    let cache_passphrase = b"cache-master-passphrase-2026";
    let wrong_cache_passphrase = b"wrong-cache-master-passphrase";

    let pdf_path = directory.path().join("secret.pdf");
    std::fs::write(&pdf_path, encrypted_pdf::build(pdf_password))?;
    let pw_file = directory.path().join("pdf.pw");
    std::fs::write(&pw_file, b"pdf-pass-open-9\n")?;
    let wrong_pw_file = directory.path().join("wrong-pdf.pw");
    std::fs::write(&wrong_pw_file, b"pdf-pass-wrong\n")?;
    let key_file = directory.path().join("cache.key");
    std::fs::write(&key_file, b"cache-master-passphrase-2026\n")?;
    let wrong_key_file = directory.path().join("wrong-cache.key");
    std::fs::write(&wrong_key_file, b"wrong-cache-master-passphrase\n")?;

    let rejected_no_key = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .arg("--password-file")
        .arg(&pw_file)
        .arg("text")
        .arg(&pdf_path)
        .output()?;
    assert_eq!(rejected_no_key.status.code(), Some(2));

    let plain_text = docsight()
        .arg("--agent")
        .arg("--password-file")
        .arg(&pw_file)
        .arg("text")
        .arg(&pdf_path)
        .output()?;
    assert!(plain_text.status.success());

    let miss_text = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .arg("--cache-key-file")
        .arg(&key_file)
        .arg("--password-file")
        .arg(&pw_file)
        .arg("text")
        .arg(&pdf_path)
        .output()?;
    assert_same_output("encrypted cache IR miss", &plain_text, &miss_text);

    let hit_text = docsight()
        .args(["--agent", "--sandbox", "--cache-dir"])
        .arg(&cache_dir)
        .arg("--cache-key-file")
        .arg(&key_file)
        .arg("--password-file")
        .arg(&pw_file)
        .arg("text")
        .arg(&pdf_path)
        .output()?;
    assert_same_output("encrypted cache sandbox IR hit", &plain_text, &hit_text);

    let wrong_pw = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .arg("--cache-key-file")
        .arg(&key_file)
        .arg("--password-file")
        .arg(&wrong_pw_file)
        .arg("text")
        .arg(&pdf_path)
        .output()?;
    assert_eq!(wrong_pw.status.code(), Some(12));
    assert!(wrong_pw.stdout.is_empty());

    let out_png = directory.path().join("secret.png");
    let plain_render = docsight()
        .arg("--agent")
        .arg("--password-file")
        .arg(&pw_file)
        .arg("render")
        .arg(&pdf_path)
        .args(["--page", "1", "--dpi", "72", "--out"])
        .arg(&out_png)
        .output()?;
    assert!(plain_render.status.success());
    let plain_png = std::fs::read(&out_png)?;

    clear_path_if_exists(&out_png)?;
    let enc_render_miss = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .arg("--cache-key-file")
        .arg(&key_file)
        .arg("--password-file")
        .arg(&pw_file)
        .arg("render")
        .arg(&pdf_path)
        .args(["--page", "1", "--dpi", "72", "--out"])
        .arg(&out_png)
        .output()?;
    assert_same_output("encrypted render miss", &plain_render, &enc_render_miss);
    assert_eq!(std::fs::read(&out_png)?, plain_png);

    clear_path_if_exists(&out_png)?;
    let enc_render_hit = docsight()
        .args(["--agent", "--sandbox", "--cache-dir"])
        .arg(&cache_dir)
        .arg("--cache-key-file")
        .arg(&key_file)
        .arg("--password-file")
        .arg(&pw_file)
        .arg("render")
        .arg(&pdf_path)
        .args(["--page", "1", "--dpi", "72", "--out"])
        .arg(&out_png)
        .output()?;
    assert_same_output(
        "encrypted render sandbox hit",
        &plain_render,
        &enc_render_hit,
    );
    assert_eq!(std::fs::read(&out_png)?, plain_png);

    let enc_diff = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .arg("--cache-key-file")
        .arg(&key_file)
        .arg("--password-before-file")
        .arg(&pw_file)
        .arg("--password-after-file")
        .arg(&pw_file)
        .arg("diff")
        .arg(&pdf_path)
        .arg(&pdf_path)
        .output()?;
    assert!(enc_diff.status.success());

    let mut files = Vec::new();
    collect_dir_files(&cache_dir, &mut files)?;
    assert!(!files.is_empty());
    for file in &files {
        let bytes = std::fs::read(file)?;
        assert!(
            !contains_bytes(&bytes, b"Confidential"),
            "plaintext document leaked in {}",
            file.display()
        );
        assert!(
            !contains_bytes(&bytes, pdf_password),
            "pdf password leaked in {}",
            file.display()
        );
        assert!(
            !contains_bytes(&bytes, wrong_pdf_password),
            "wrong pdf password leaked in {}",
            file.display()
        );
        assert!(
            !contains_bytes(&bytes, cache_passphrase),
            "cache passphrase leaked in {}",
            file.display()
        );
        assert!(
            !contains_bytes(&bytes, wrong_cache_passphrase),
            "wrong passphrase leaked in {}",
            file.display()
        );
    }

    let wrong_key = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .arg("--cache-key-file")
        .arg(&wrong_key_file)
        .args(["cache", "stats"])
        .output()?;
    assert!(!wrong_key.status.success());

    let missing_key = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .args(["cache", "stats"])
        .output()?;
    assert_eq!(missing_key.status.code(), Some(2));

    let stats_out = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .arg("--cache-key-file")
        .arg(&key_file)
        .args(["cache", "stats"])
        .output()?;
    assert!(stats_out.status.success());
    let stats_json: serde_json::Value = serde_json::from_slice(&stats_out.stdout)?;
    assert_eq!(stats_json["result"]["stats"]["encrypted"], true);
    assert_eq!(stats_json["result"]["stats"]["entries"], 1);
    assert_eq!(stats_json["result"]["stats"]["artifact_entries"], 2);

    let raster_dir = cache_dir.join("v1").join("artifacts").join("raster");
    let raster_entry = std::fs::read_dir(&raster_dir)?
        .next()
        .ok_or("encrypted raster entry")??
        .path();
    let mut tampered = std::fs::read(&raster_entry)?;
    let mid = tampered.len() / 2;
    tampered[mid] ^= 0x01;
    std::fs::write(&raster_entry, &tampered)?;

    clear_path_if_exists(&out_png)?;
    let healed = docsight()
        .args(["--cache-dir"])
        .arg(&cache_dir)
        .arg("--cache-key-file")
        .arg(&key_file)
        .arg("--password-file")
        .arg(&pw_file)
        .arg("render")
        .arg(&pdf_path)
        .args(["--page", "1", "--dpi", "72", "--out"])
        .arg(&out_png)
        .output()?;
    assert!(healed.status.success());
    assert!(
        String::from_utf8(healed.stderr)?.contains("CACHE_ENTRY_QUARANTINED"),
        "tampered encrypted artifact must quarantine"
    );
    assert_eq!(std::fs::read(&out_png)?, plain_png);

    let clear_out = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&cache_dir)
        .arg("--cache-key-file")
        .arg(&key_file)
        .args(["cache", "clear"])
        .output()?;
    assert!(clear_out.status.success());
    assert!(cache_dir.join("v1").join("encryption.meta").is_file());

    let plain_pop = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&plain_cache_dir)
        .arg("outline")
        .arg(fixture("sample_headings.docx"))
        .output()?;
    assert!(plain_pop.status.success());
    let plain_with_key = docsight()
        .args(["--agent", "--cache-dir"])
        .arg(&plain_cache_dir)
        .arg("--cache-key-file")
        .arg(&key_file)
        .args(["cache", "stats"])
        .output()?;
    assert_eq!(plain_with_key.status.code(), Some(2));
    Ok(())
}

#[test]
fn sandbox_visual_diff_verifies_and_reuses_cached_artifacts() -> TestResult {
    let directory = tempfile::tempdir()?;
    let cache_dir = directory.path().join("diff-cache");
    let diff_dir = directory.path().join("diff-out");
    let diff_dir_text = diff_dir.to_str().ok_or("diff dir path")?;
    let before = fixture("sample_headings.docx");
    let before_text = before.to_str().ok_or("before path")?;
    let after = fixture("sample_tables.docx");
    let after_text = after.to_str().ok_or("after path")?;
    let args = [
        "diff",
        before_text,
        after_text,
        "--visual",
        "--visual-heatmap",
        "--blink-gif",
        "--dpi",
        "36",
        "--out-dir",
        diff_dir_text,
    ];

    let plain = docsight().arg("--agent").args(args).output()?;
    assert!(
        plain.status.success(),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    let mut plain_files: std::collections::BTreeMap<String, Vec<u8>> =
        std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(&diff_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        plain_files.insert(name, std::fs::read(entry.path())?);
    }
    assert!(!plain_files.is_empty());

    std::fs::remove_dir_all(&diff_dir)?;
    let sandbox_miss = docsight()
        .args(["--agent", "--sandbox", "--cache-dir"])
        .arg(&cache_dir)
        .args(args)
        .output()?;
    assert_same_output("sandbox visual diff miss", &plain, &sandbox_miss);
    let mut miss_files: std::collections::BTreeMap<String, Vec<u8>> =
        std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(&diff_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        miss_files.insert(name, std::fs::read(entry.path())?);
    }
    assert_eq!(miss_files, plain_files);

    std::fs::remove_dir_all(&diff_dir)?;
    let sandbox_hit = docsight()
        .args(["--agent", "--sandbox", "--cache-dir"])
        .arg(&cache_dir)
        .args(args)
        .output()?;
    assert_same_output("sandbox visual diff hit", &plain, &sandbox_hit);
    let mut hit_files: std::collections::BTreeMap<String, Vec<u8>> =
        std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(&diff_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        hit_files.insert(name, std::fs::read(entry.path())?);
    }
    assert_eq!(hit_files, plain_files);
    Ok(())
}
