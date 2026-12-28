use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread;
use std::time::Duration;
use zip::{CompressionMethod, DateTime, ZipWriter, write::SimpleFileOptions};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const TARGET: &str = env!("DOCSIGHT_BUILD_TARGET");
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn docsight_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_docsight"))
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("validation")
        .join(name)
}

fn binary_name() -> &'static str {
    if TARGET == "x86_64-pc-windows-msvc" {
        "docsight.exe"
    } else {
        "docsight"
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let mut out = String::with_capacity(64);
    for byte in hasher.finalize() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

struct MockServer {
    addr: String,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(routes: BTreeMap<String, (u16, String, Vec<u8>)>) -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = format!("http://{}", listener.local_addr()?);
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_clone = Arc::clone(&hits);
        let stop_clone = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        hits_clone.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut request_buf = [0u8; 8192];
                        let read = stream.read(&mut request_buf).unwrap_or(0);
                        let request = String::from_utf8_lossy(&request_buf[..read]);
                        let path = request
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let (status, content_type, body) =
                            routes.get(path).cloned().unwrap_or_else(|| {
                                (404, "text/plain".to_owned(), b"not found".to_vec())
                            });
                        let reason = if status == 200 { "OK" } else { "Not Found" };
                        let header = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            addr,
            hits,
            stop,
            handle: Some(handle),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.addr, path)
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn build_release_zip(
    version: &str,
    binary_bytes: &[u8],
    extra_files: &[(&str, &[u8])],
    manifest_binary_sha_override: Option<&str>,
) -> TestResult<(String, Vec<u8>, String)> {
    let base = format!("docsight-{version}-{TARGET}");
    let archive_name = format!("{base}.zip");
    let bin_name = binary_name();
    let mut entries: BTreeMap<String, (Vec<u8>, bool)> = BTreeMap::new();
    entries.insert(bin_name.to_owned(), (binary_bytes.to_vec(), true));
    for (name, content) in extra_files {
        entries.insert((*name).to_owned(), (content.to_vec(), false));
    }
    let mut files = Vec::new();
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        for (name, (bytes, executable)) in &entries {
            let digest = if *executable {
                manifest_binary_sha_override
                    .map(str::to_owned)
                    .unwrap_or_else(|| sha256_hex(bytes))
            } else {
                sha256_hex(bytes)
            };
            files.push(json!({
                "path": name,
                "size": bytes.len() as u64,
                "sha256": digest,
                "executable": executable,
            }));
            let options = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .last_modified_time(DateTime::default())
                .unix_permissions(if *executable { 0o755 } else { 0o644 });
            writer.start_file(format!("{base}/{name}"), options)?;
            writer.write_all(bytes)?;
        }
        let exec_sha = manifest_binary_sha_override
            .map(str::to_owned)
            .unwrap_or_else(|| sha256_hex(binary_bytes));
        let manifest = json!({
            "schema": "docsight.release/v1",
            "version": version,
            "target": TARGET,
            "revision": "a".repeat(40),
            "toolchain": "1.96.0",
            "executable_schema": "docsight.agent/v2",
            "executable_sha256": exec_sha,
            "files": files,
        });
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(DateTime::default())
            .unix_permissions(0o644);
        writer.start_file(format!("{base}/release-manifest.json"), options)?;
        writer.write_all(&manifest_bytes)?;
        writer.finish()?;
    }
    let zip_bytes = cursor.into_inner();
    let sidecar = format!("{}  {archive_name}\n", sha256_hex(&zip_bytes));
    Ok((archive_name, zip_bytes, sidecar))
}

fn start_release_server(
    version: &str,
    binary_bytes: &[u8],
    extra_files: &[(&str, &[u8])],
    sidecar_override: Option<String>,
    manifest_binary_sha_override: Option<&str>,
) -> TestResult<MockServer> {
    let (archive_name, zip_bytes, default_sidecar) = build_release_zip(
        version,
        binary_bytes,
        extra_files,
        manifest_binary_sha_override,
    )?;
    let sidecar = sidecar_override.unwrap_or(default_sidecar);
    let sidecar_name = format!("{archive_name}.sha256");

    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let base_url = format!("http://{}", listener.local_addr()?);
    let release_json = serde_json::to_vec(&json!({
        "tag_name": format!("v{version}"),
        "draft": false,
        "prerelease": false,
        "html_url": format!("{base_url}/releases/tag/v{version}"),
        "assets": [
            {
                "name": archive_name,
                "browser_download_url": format!("{base_url}/assets/{archive_name}"),
            },
            {
                "name": sidecar_name,
                "browser_download_url": format!("{base_url}/assets/{sidecar_name}"),
            }
        ]
    }))?;
    let mut routes = BTreeMap::new();
    routes.insert(
        "/releases/latest".to_owned(),
        (200, "application/json".to_owned(), release_json),
    );
    routes.insert(
        format!("/assets/{archive_name}"),
        (200, "application/zip".to_owned(), zip_bytes),
    );
    routes.insert(
        format!("/assets/{sidecar_name}"),
        (200, "text/plain".to_owned(), sidecar.into_bytes()),
    );
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let hits_clone = Arc::clone(&hits);
    let stop_clone = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_clone.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    hits_clone.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut request_buf = [0u8; 8192];
                    let read = stream.read(&mut request_buf).unwrap_or(0);
                    let request = String::from_utf8_lossy(&request_buf[..read]);
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, content_type, body) = routes
                        .get(path)
                        .cloned()
                        .unwrap_or_else(|| (404, "text/plain".to_owned(), b"not found".to_vec()));
                    let reason = if status == 200 { "OK" } else { "Not Found" };
                    let header = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&body);
                    let _ = stream.flush();
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    Ok(MockServer {
        addr: base_url,
        hits,
        stop,
        handle: Some(handle),
    })
}

fn copy_test_binary(dir: &Path) -> TestResult<(PathBuf, Vec<u8>)> {
    let dest = dir.join(binary_name());
    fs::copy(docsight_bin(), &dest)?;
    let bytes = fs::read(&dest)?;
    Ok((dest, bytes))
}

fn make_updated_binary(original: &[u8]) -> Vec<u8> {
    let mut updated = original.to_vec();
    updated.extend_from_slice(b"\nDOCSIGHT_UPDATED_TEST_MARKER_9_9_9\n");
    updated
}

fn run_with_stdin(
    executable: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    stdin_data: &str,
) -> TestResult<std::process::Output> {
    let mut command = Command::new(executable);
    command
        .args(args)
        .env_remove("CI")
        .env_remove("DOCSIGHT_AGENT")
        .env_remove("DOCSIGHT_NO_UPDATE_CHECK")
        .env_remove("DOCSIGHT_UPDATE_FORCE_INTERACTIVE")
        .env_remove("DOCSIGHT_UPDATE_FORCE_CHECK")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    let mut child = command.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_data.as_bytes())?;
    }
    Ok(child.wait_with_output()?)
}

#[test]
fn update_rejects_agent_ndjson_sandbox_and_machine_limits() -> TestResult {
    for args in [
        vec!["--agent", "update", "--check"],
        vec!["--ndjson", "update", "--check"],
        vec!["--sandbox", "update", "--check"],
        vec!["--max-bytes", "1024", "update", "--check"],
    ] {
        let output = Command::new(docsight_bin()).args(&args).output()?;
        assert_eq!(output.status.code(), Some(2), "args={args:?}");
        assert!(output.stdout.is_empty());
    }
    Ok(())
}

#[test]
fn capabilities_marks_update_as_human_only() -> TestResult {
    let output = Command::new(docsight_bin())
        .args(["--agent", "capabilities"])
        .output()?;
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout)?;
    let capability = value["result"]["commands"]
        .as_array()
        .and_then(|commands| commands.iter().find(|command| command["name"] == "update"))
        .ok_or("update capability")?;
    assert_eq!(capability["ndjson"], false);
    assert_eq!(capability["ndjson_events"], json!([]));
    assert_eq!(capability["result_schema"], Value::Null);
    assert_eq!(capability["formats"], json!([]));
    Ok(())
}

#[test]
fn non_interactive_and_agent_calls_never_contact_update_server_or_write_state() -> TestResult {
    let server = MockServer::start(BTreeMap::new())?;
    let state_dir = tempfile::tempdir()?;
    let api_url = server.url("/releases/latest");
    let state_str = state_dir.path().to_str().ok_or("state path")?;
    let doc = fixture("sample_headings.docx");
    let doc_str = doc.to_str().ok_or("doc path")?;

    type Case<'a> = (Vec<&'a str>, Vec<(&'a str, &'a str)>);
    let cases: Vec<Case<'_>> = vec![
        (
            vec!["--agent", "capabilities"],
            vec![("DOCSIGHT_UPDATE_FORCE_INTERACTIVE", "1")],
        ),
        (
            vec!["--agent", "inspect", doc_str],
            vec![("DOCSIGHT_UPDATE_FORCE_INTERACTIVE", "1")],
        ),
        (
            vec!["--ndjson", "inspect", doc_str],
            vec![("DOCSIGHT_UPDATE_FORCE_INTERACTIVE", "1")],
        ),
        (
            vec!["inspect", doc_str, "--json"],
            vec![("DOCSIGHT_UPDATE_FORCE_INTERACTIVE", "1")],
        ),
        (
            vec!["--quiet", "inspect", doc_str],
            vec![("DOCSIGHT_UPDATE_FORCE_INTERACTIVE", "1")],
        ),
        (
            vec!["--no-update-check", "inspect", doc_str],
            vec![("DOCSIGHT_UPDATE_FORCE_INTERACTIVE", "1")],
        ),
        (
            vec!["inspect", doc_str],
            vec![
                ("DOCSIGHT_UPDATE_FORCE_INTERACTIVE", "1"),
                ("DOCSIGHT_NO_UPDATE_CHECK", "1"),
            ],
        ),
        (
            vec!["inspect", doc_str],
            vec![("DOCSIGHT_UPDATE_FORCE_INTERACTIVE", "1"), ("CI", "true")],
        ),
        (vec!["inspect", doc_str], vec![]),
        (
            vec!["--version"],
            vec![("DOCSIGHT_UPDATE_FORCE_INTERACTIVE", "1")],
        ),
    ];

    for (args, extra_envs) in cases {
        let mut envs = vec![
            ("DOCSIGHT_UPDATE_API_URL", api_url.as_str()),
            ("DOCSIGHT_UPDATE_STATE_DIR", state_str),
        ];
        envs.extend(extra_envs);
        let output = run_with_stdin(&docsight_bin(), &args, &envs, "")?;
        assert!(
            output.status.success(),
            "args={args:?} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    assert_eq!(server.hits(), 0);
    assert!(fs::read_dir(state_dir.path())?.next().is_none());
    Ok(())
}

#[test]
fn startup_prompt_supports_skip_dismiss_and_verified_self_update() -> TestResult {
    let install_dir = tempfile::tempdir()?;
    let state_dir = tempfile::tempdir()?;
    let (exe_path, original_bytes) = copy_test_binary(install_dir.path())?;
    let updated_bytes = make_updated_binary(&original_bytes);
    let expected_updated_sha = sha256_hex(&updated_bytes);

    let server = start_release_server("9.9.9", &updated_bytes, &[], None, None)?;
    let api_url = server.url("/releases/latest");
    let state_str = state_dir.path().to_str().ok_or("state path")?;
    let doc = fixture("sample_headings.docx");
    let doc_str = doc.to_str().ok_or("doc path")?;
    let base_envs = [
        ("DOCSIGHT_UPDATE_API_URL", api_url.as_str()),
        ("DOCSIGHT_UPDATE_STATE_DIR", state_str),
        ("DOCSIGHT_UPDATE_FORCE_INTERACTIVE", "1"),
    ];

    let skip_once = run_with_stdin(&exe_path, &["inspect", doc_str], &base_envs, "2\n")?;
    assert!(skip_once.status.success());
    let stderr = String::from_utf8_lossy(&skip_once.stderr);
    assert!(stderr.contains(&format!("Update available: {VERSION} -> 9.9.9")));
    assert!(stderr.contains("1. Update now"));
    assert!(stderr.contains("2. Skip"));
    assert!(stderr.contains("3. Skip until next version"));
    assert_eq!(server.hits(), 1);
    assert_eq!(
        sha256_hex(&fs::read(&exe_path)?),
        sha256_hex(&original_bytes)
    );

    let cached_skip = run_with_stdin(&exe_path, &["inspect", doc_str], &base_envs, "3\n")?;
    assert!(cached_skip.status.success());
    let stderr = String::from_utf8_lossy(&cached_skip.stderr);
    assert!(stderr.contains("Skipped update 9.9.9"));
    assert_eq!(server.hits(), 1);

    let suppressed = run_with_stdin(&exe_path, &["inspect", doc_str], &base_envs, "")?;
    assert!(suppressed.status.success());
    let suppressed_stderr = String::from_utf8_lossy(&suppressed.stderr);
    assert!(!suppressed_stderr.contains("Update available:"));
    assert!(!suppressed_stderr.contains("Choose an option"));
    assert_eq!(server.hits(), 1);

    let fresh_state = tempfile::tempdir()?;
    let fresh_state_str = fresh_state.path().to_str().ok_or("fresh state path")?;
    let update_envs = [
        ("DOCSIGHT_UPDATE_API_URL", api_url.as_str()),
        ("DOCSIGHT_UPDATE_STATE_DIR", fresh_state_str),
        ("DOCSIGHT_UPDATE_FORCE_INTERACTIVE", "1"),
    ];
    let updated_run = run_with_stdin(&exe_path, &["inspect", doc_str], &update_envs, "1\n")?;
    assert!(
        updated_run.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&updated_run.stderr)
    );
    let update_stderr = String::from_utf8_lossy(&updated_run.stderr);
    assert!(update_stderr.contains(&format!("Updated docsight {VERSION} -> 9.9.9.")));
    assert!(!updated_run.stdout.is_empty());
    assert_eq!(sha256_hex(&fs::read(&exe_path)?), expected_updated_sha);

    let bare_dir = tempfile::tempdir()?;
    let bare_state = tempfile::tempdir()?;
    let (bare_exe, _) = copy_test_binary(bare_dir.path())?;
    let bare_state_str = bare_state.path().to_str().ok_or("bare state path")?;
    let bare_envs = [
        ("DOCSIGHT_UPDATE_API_URL", api_url.as_str()),
        ("DOCSIGHT_UPDATE_STATE_DIR", bare_state_str),
        ("DOCSIGHT_UPDATE_FORCE_INTERACTIVE", "1"),
    ];
    let bare_run = run_with_stdin(&bare_exe, &[], &bare_envs, "1\n")?;
    assert!(
        bare_run.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&bare_run.stderr)
    );
    assert_eq!(sha256_hex(&fs::read(&bare_exe)?), expected_updated_sha);
    Ok(())
}

#[test]
fn explicit_update_command_verifies_bundle_and_fails_closed_on_tampering() -> TestResult {
    let install_dir = tempfile::tempdir()?;
    let state_dir = tempfile::tempdir()?;
    let (exe_path, original_bytes) = copy_test_binary(install_dir.path())?;
    let updated_bytes = make_updated_binary(&original_bytes);
    let expected_updated_sha = sha256_hex(&updated_bytes);

    fs::write(install_dir.path().join("release-manifest.json"), b"{}\n")?;
    fs::write(install_dir.path().join("README.md"), b"old readme\n")?;

    let server = start_release_server(
        "9.9.9",
        &updated_bytes,
        &[("README.md", b"new readme 9.9.9\n")],
        None,
        None,
    )?;
    let api_url = server.url("/releases/latest");
    let state_str = state_dir.path().to_str().ok_or("state path")?;
    let envs = [
        ("DOCSIGHT_UPDATE_API_URL", api_url.as_str()),
        ("DOCSIGHT_UPDATE_STATE_DIR", state_str),
    ];

    let check = run_with_stdin(&exe_path, &["update", "--check"], &envs, "")?;
    assert!(check.status.success());
    let check_stdout = String::from_utf8_lossy(&check.stdout);
    assert!(check_stdout.contains(&format!("Update available: {VERSION} -> 9.9.9")));
    assert_eq!(
        sha256_hex(&fs::read(&exe_path)?),
        sha256_hex(&original_bytes)
    );

    let install = run_with_stdin(&exe_path, &["update", "--yes"], &envs, "")?;
    assert!(
        install.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&install.stderr)
    );
    assert_eq!(sha256_hex(&fs::read(&exe_path)?), expected_updated_sha);
    assert_eq!(
        fs::read_to_string(install_dir.path().join("README.md"))?,
        "new readme 9.9.9\n"
    );
    let updated_manifest: Value =
        serde_json::from_slice(&fs::read(install_dir.path().join("release-manifest.json"))?)?;
    assert_eq!(updated_manifest["version"], "9.9.9");

    let downgrade_server = start_release_server("0.0.1", &updated_bytes, &[], None, None)?;
    let downgrade_url = downgrade_server.url("/releases/latest");
    let downgrade_dir = tempfile::tempdir()?;
    let (downgrade_exe, downgrade_orig) = copy_test_binary(downgrade_dir.path())?;
    let downgrade_out = run_with_stdin(
        &downgrade_exe,
        &["update", "--yes"],
        &[
            ("DOCSIGHT_UPDATE_API_URL", downgrade_url.as_str()),
            ("DOCSIGHT_UPDATE_STATE_DIR", state_str),
        ],
        "",
    )?;
    assert!(downgrade_out.status.success());
    assert!(String::from_utf8_lossy(&downgrade_out.stdout).contains("is up to date"));
    assert_eq!(
        sha256_hex(&fs::read(&downgrade_exe)?),
        sha256_hex(&downgrade_orig)
    );

    let bad_sidecar_server = start_release_server(
        "9.9.9",
        &updated_bytes,
        &[],
        Some(format!("{}  docsight-9.9.9-{TARGET}.zip\n", "0".repeat(64))),
        None,
    )?;
    let bad_sidecar_url = bad_sidecar_server.url("/releases/latest");
    let bad_sidecar_out = run_with_stdin(
        &downgrade_exe,
        &["update", "--yes"],
        &[
            ("DOCSIGHT_UPDATE_API_URL", bad_sidecar_url.as_str()),
            ("DOCSIGHT_UPDATE_STATE_DIR", state_str),
        ],
        "",
    )?;
    assert!(!bad_sidecar_out.status.success());
    assert_eq!(
        sha256_hex(&fs::read(&downgrade_exe)?),
        sha256_hex(&downgrade_orig)
    );

    let bad_manifest_server =
        start_release_server("9.9.9", &updated_bytes, &[], None, Some(&"f".repeat(64)))?;
    let bad_manifest_url = bad_manifest_server.url("/releases/latest");
    let bad_manifest_out = run_with_stdin(
        &downgrade_exe,
        &["update", "--yes"],
        &[
            ("DOCSIGHT_UPDATE_API_URL", bad_manifest_url.as_str()),
            ("DOCSIGHT_UPDATE_STATE_DIR", state_str),
        ],
        "",
    )?;
    assert!(!bad_manifest_out.status.success());
    assert_eq!(
        sha256_hex(&fs::read(&downgrade_exe)?),
        sha256_hex(&downgrade_orig)
    );

    let bad_binary_server = start_release_server("9.9.9", &vec![b'X'; 512], &[], None, None)?;
    let bad_binary_url = bad_binary_server.url("/releases/latest");
    let bad_binary_out = run_with_stdin(
        &downgrade_exe,
        &["update", "--yes"],
        &[
            ("DOCSIGHT_UPDATE_API_URL", bad_binary_url.as_str()),
            ("DOCSIGHT_UPDATE_STATE_DIR", state_str),
        ],
        "",
    )?;
    assert!(!bad_binary_out.status.success());
    assert_eq!(
        sha256_hex(&fs::read(&downgrade_exe)?),
        sha256_hex(&downgrade_orig)
    );

    let insecure_out = run_with_stdin(
        &downgrade_exe,
        &["update", "--check"],
        &[
            (
                "DOCSIGHT_UPDATE_API_URL",
                "http://example.com/releases/latest",
            ),
            ("DOCSIGHT_UPDATE_STATE_DIR", state_str),
        ],
        "",
    )?;
    assert!(!insecure_out.status.success());

    let dead_listener = TcpListener::bind("127.0.0.1:0")?;
    let dead_url = format!("http://{}/releases/latest", dead_listener.local_addr()?);
    drop(dead_listener);
    let doc = fixture("sample_headings.docx");
    let doc_str = doc.to_str().ok_or("doc path")?;
    let offline_state = tempfile::tempdir()?;
    let offline_state_str = offline_state.path().to_str().ok_or("offline state path")?;
    let offline_inspect = run_with_stdin(
        &downgrade_exe,
        &["inspect", doc_str],
        &[
            ("DOCSIGHT_UPDATE_API_URL", dead_url.as_str()),
            ("DOCSIGHT_UPDATE_STATE_DIR", offline_state_str),
            ("DOCSIGHT_UPDATE_FORCE_INTERACTIVE", "1"),
        ],
        "",
    )?;
    assert!(offline_inspect.status.success());

    let offline_update = run_with_stdin(
        &downgrade_exe,
        &["update", "--check"],
        &[
            ("DOCSIGHT_UPDATE_API_URL", dead_url.as_str()),
            ("DOCSIGHT_UPDATE_STATE_DIR", offline_state_str),
        ],
        "",
    )?;
    assert!(!offline_update.status.success());
    let _ = File::open(&downgrade_exe)?;
    Ok(())
}
