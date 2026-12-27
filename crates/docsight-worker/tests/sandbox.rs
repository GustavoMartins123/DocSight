use docsight_worker::{
    SANDBOX_CHILD_ENV, SANDBOX_POLICY_ENV, SANDBOX_READ_PATHS_ENV, SANDBOX_WRITE_PATHS_ENV,
    SandboxPolicy, run_in_sandbox_with_env,
};
use std::io::{self, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const NETWORK_PROBE_ENDPOINT_ENV: &str = "DOCSIGHT_NETWORK_PROBE_ENDPOINT";
const FILESYSTEM_PROBE_PATH_ENV: &str = "DOCSIGHT_FILESYSTEM_PROBE_PATH";
const READ_PROBE_PATH_ENV: &str = "DOCSIGHT_READ_PROBE_PATH";
const SLEEP_PROBE_MS_ENV: &str = "DOCSIGHT_SLEEP_PROBE_MS";
const WRITE_PROBE_DIRECTORY_ENV: &str = "DOCSIGHT_FILESYSTEM_WRITE_PROBE_DIR";
const WRITE_PROBE_INPUT_ENV: &str = "DOCSIGHT_FILESYSTEM_WRITE_PROBE_INPUT";
const WRITE_PROBE_DENIED_ENV: &str = "DOCSIGHT_FILESYSTEM_WRITE_PROBE_DENIED";
const WRITE_PROBE_CONTENT: &[u8] = b"declared write path";

fn probe_args(fixture_name: &str) -> Vec<String> {
    vec![
        "--exact".to_owned(),
        fixture_name.to_owned(),
        "--ignored".to_owned(),
        "--nocapture".to_owned(),
    ]
}

fn require_child_sandbox() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os(SANDBOX_CHILD_ENV).is_none() {
        return Err("probe fixture must be invoked with DOCSIGHT_SANDBOX_CHILD=1".into());
    }
    docsight_worker::apply_sandbox_limits_if_child()?;
    Ok(())
}

#[test]
fn a_sandboxed_worker_without_a_policy_fails_closed() -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new(std::env::current_exe()?)
        .args(probe_args("missing_policy_probe_fixture"))
        .env(SANDBOX_CHILD_ENV, "1")
        .env_remove(SANDBOX_POLICY_ENV)
        .output()?;
    assert_eq!(output.status.code(), Some(30));
    let stdout = String::from_utf8(output.stdout)?;
    assert!(!stdout.contains("BACKEND_FAILURE"), "{stdout}");
    assert!(!stdout.contains(SANDBOX_POLICY_ENV), "{stdout}");
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("BACKEND_FAILURE"), "{stderr}");
    assert!(stderr.contains(SANDBOX_POLICY_ENV), "{stderr}");
    assert!(stderr.contains("missing"), "{stderr}");
    Ok(())
}

#[test]
#[ignore = "Invoked as a subprocess fixture by sandbox tests"]
fn missing_policy_probe_fixture() {
    if let Err(error) = docsight_worker::apply_sandbox_limits_if_child() {
        let code = error.exit_code();
        let _ = writeln!(io::stderr(), "{}: {}", error.diagnostic().code, error);
        std::process::exit(i32::from(code));
    }
    std::process::exit(0);
}

#[test]
fn network_access_is_denied() -> Result<(), Box<dyn std::error::Error>> {
    let worker = std::env::current_exe()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let endpoint = listener.local_addr()?.to_string();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            drop(connection);
        }
    });
    let output = run_in_sandbox_with_env(
        &worker,
        &SandboxPolicy::default(),
        &probe_args("network_probe_fixture"),
        &[
            (SANDBOX_CHILD_ENV.to_owned(), "1".to_owned()),
            (NETWORK_PROBE_ENDPOINT_ENV.to_owned(), endpoint),
        ],
    )?;
    assert_eq!(
        output.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
#[ignore = "Invoked as a subprocess fixture by sandbox tests"]
fn network_probe_fixture() -> Result<(), Box<dyn std::error::Error>> {
    require_child_sandbox()?;
    let endpoint = std::env::var(NETWORK_PROBE_ENDPOINT_ENV)?;
    let address: std::net::SocketAddr = endpoint.parse()?;
    match std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)) {
        Err(error) if network_access_denied(&error) => Ok(()),
        other => Err(format!("expected denied network access, got {other:?}").into()),
    }
}

#[cfg(unix)]
fn network_access_denied(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EPERM)
}

#[cfg(target_os = "windows")]
fn network_access_denied(error: &io::Error) -> bool {
    const WSAEACCES: i32 = 10013;
    error.kind() == io::ErrorKind::TimedOut || error.raw_os_error() == Some(WSAEACCES)
}

#[cfg(not(any(unix, target_os = "windows")))]
fn network_access_denied(_error: &io::Error) -> bool {
    false
}

#[test]
fn reads_outside_the_allowlist_are_denied() -> Result<(), Box<dyn std::error::Error>> {
    let worker = std::env::current_exe()?;
    let forbidden_dir = tempfile::tempdir()?;
    let forbidden_path = forbidden_dir.path().join("private.txt");
    std::fs::write(&forbidden_path, b"private")?;
    let output = run_in_sandbox_with_env(
        &worker,
        &SandboxPolicy::default(),
        &probe_args("filesystem_read_probe_fixture"),
        &[
            (SANDBOX_CHILD_ENV.to_owned(), "1".to_owned()),
            (
                FILESYSTEM_PROBE_PATH_ENV.to_owned(),
                forbidden_path.to_string_lossy().into_owned(),
            ),
        ],
    )?;
    assert_eq!(
        output.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
#[ignore = "Invoked as a subprocess fixture by sandbox tests"]
fn filesystem_read_probe_fixture() -> Result<(), Box<dyn std::error::Error>> {
    require_child_sandbox()?;
    let path =
        std::env::var_os(FILESYSTEM_PROBE_PATH_ENV).ok_or("missing filesystem read probe path")?;
    match std::fs::read(path) {
        Err(error) if access_denied(&error) => Ok(()),
        other => Err(format!("expected denied read access, got {other:?}").into()),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn access_denied(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EACCES) | Some(libc::EPERM))
}

#[cfg(target_os = "windows")]
fn access_denied(error: &io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    error.raw_os_error() == Some(ERROR_ACCESS_DENIED)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn access_denied(_error: &io::Error) -> bool {
    false
}

#[test]
fn cpu_budget_terminates_busy_worker() -> Result<(), Box<dyn std::error::Error>> {
    let worker = std::env::current_exe()?;
    let policy = SandboxPolicy {
        cpu_timeout_secs: Some(1),
        ..SandboxPolicy::default()
    };
    let start = Instant::now();
    let result = run_in_sandbox_with_env(
        &worker,
        &policy,
        &probe_args("cpu_hog_probe_fixture"),
        &[(SANDBOX_CHILD_ENV.to_owned(), "1".to_owned())],
    );
    assert!(start.elapsed() < Duration::from_secs(15));
    let error = match result {
        Err(error) => error,
        Ok(_) => {
            return Err(io::Error::other("busy worker stayed within its CPU budget").into());
        }
    };
    #[cfg(unix)]
    {
        assert_eq!(error.exit_code(), 13);
        assert!(
            error.to_string().contains("CPU time limit of 1 seconds"),
            "{error}"
        );
    }
    #[cfg(not(unix))]
    assert_eq!(error.exit_code(), 30);
    Ok(())
}

#[test]
#[ignore = "Invoked as a subprocess fixture by sandbox tests"]
fn cpu_hog_probe_fixture() -> Result<(), Box<dyn std::error::Error>> {
    require_child_sandbox()?;
    let mut counter: u64 = 0;
    loop {
        counter = std::hint::black_box(counter.wrapping_add(1));
    }
}

fn sleeping_worker(
    policy: &SandboxPolicy,
    milliseconds: u64,
) -> Result<docsight_worker::WorkerOutput, docsight_core::DocsightError> {
    let worker = std::env::current_exe().map_err(|source| docsight_core::DocsightError::Io {
        path: PathBuf::from("<current-exe>"),
        source,
    })?;
    run_in_sandbox_with_env(
        &worker,
        policy,
        &probe_args("sleep_probe_fixture"),
        &[
            (SANDBOX_CHILD_ENV.to_owned(), "1".to_owned()),
            (SLEEP_PROBE_MS_ENV.to_owned(), milliseconds.to_string()),
        ],
    )
}

#[test]
#[ignore = "Invoked as a subprocess fixture by sandbox tests"]
fn sleep_probe_fixture() -> Result<(), Box<dyn std::error::Error>> {
    require_child_sandbox()?;
    let milliseconds = std::env::var(SLEEP_PROBE_MS_ENV)?.parse::<u64>()?;
    std::thread::sleep(Duration::from_millis(milliseconds));
    Ok(())
}

#[test]
fn waiting_does_not_count_against_the_cpu_budget() -> Result<(), Box<dyn std::error::Error>> {
    let policy = SandboxPolicy {
        cpu_timeout_secs: Some(1),
        wall_timeout_secs: Some(20),
        ..SandboxPolicy::default()
    };
    let output = sleeping_worker(&policy, 2_500)?;
    assert_eq!(output.exit_code, 0);
    Ok(())
}

#[test]
fn a_blocked_worker_is_stopped_at_the_wall_clock_limit() -> Result<(), Box<dyn std::error::Error>> {
    let policy = SandboxPolicy {
        cpu_timeout_secs: Some(30),
        wall_timeout_secs: Some(1),
        ..SandboxPolicy::default()
    };
    let start = Instant::now();
    let error = match sleeping_worker(&policy, 60_000) {
        Err(error) => error,
        Ok(_) => return Err("a worker blocked past its wall-clock limit completed".into()),
    };
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(error.exit_code(), 30);
    assert!(
        error.to_string().contains("wall-clock limit of 1 seconds"),
        "{error}"
    );
    Ok(())
}

#[test]
fn declared_read_paths_stay_readable_inside_the_sandbox() -> Result<(), Box<dyn std::error::Error>>
{
    let worker = std::env::current_exe()?;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("validation")
        .join("sample_headings.docx")
        .canonicalize()?;
    let fixture_text = fixture.to_string_lossy().into_owned();
    let mut args = probe_args("declared_read_probe_fixture");
    args.push(fixture_text.clone());
    let output = run_in_sandbox_with_env(
        &worker,
        &SandboxPolicy::default(),
        &args,
        &[
            (SANDBOX_CHILD_ENV.to_owned(), "1".to_owned()),
            (READ_PROBE_PATH_ENV.to_owned(), fixture_text),
        ],
    )?;
    assert_eq!(
        output.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
#[ignore = "Invoked as a subprocess fixture by sandbox tests"]
fn declared_read_probe_fixture() -> Result<(), Box<dyn std::error::Error>> {
    require_child_sandbox()?;
    let path = std::env::var_os(READ_PROBE_PATH_ENV).ok_or("missing read probe path")?;
    let bytes = std::fs::read(path)?;
    assert!(bytes.starts_with(b"PK\x03\x04"));
    Ok(())
}

#[test]
fn declared_write_paths_stay_writable_inside_the_sandbox() -> Result<(), Box<dyn std::error::Error>>
{
    let worker = std::env::current_exe()?;
    let handoff = tempfile::tempdir()?;
    let denied = tempfile::tempdir()?;
    let input = handoff.path().join("probe.input");
    std::fs::write(&input, b"key")?;
    let declared_reads = serde_json::to_string(&[input.to_string_lossy()])?;
    let declared_writes = serde_json::to_string(&[handoff.path().to_string_lossy()])?;

    let output = run_in_sandbox_with_env(
        &worker,
        &SandboxPolicy::default(),
        &probe_args("filesystem_write_probe_fixture"),
        &[
            (SANDBOX_CHILD_ENV.to_owned(), "1".to_owned()),
            (SANDBOX_READ_PATHS_ENV.to_owned(), declared_reads),
            (SANDBOX_WRITE_PATHS_ENV.to_owned(), declared_writes),
            (
                WRITE_PROBE_DIRECTORY_ENV.to_owned(),
                handoff.path().to_string_lossy().into_owned(),
            ),
            (
                WRITE_PROBE_INPUT_ENV.to_owned(),
                input.to_string_lossy().into_owned(),
            ),
            (
                WRITE_PROBE_DENIED_ENV.to_owned(),
                denied.path().to_string_lossy().into_owned(),
            ),
        ],
    )?;

    assert_eq!(
        output.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(handoff.path().join("probe.result"))?,
        WRITE_PROBE_CONTENT
    );
    assert!(!handoff.path().join("probe.partial").exists());
    assert!(!denied.path().join("probe.denied").exists());
    Ok(())
}

#[test]
fn staged_artifact_env_blocks_direct_write_to_out_directory()
-> Result<(), Box<dyn std::error::Error>> {
    let worker = std::env::current_exe()?;
    let handoff = tempfile::tempdir()?;
    let user_output_dir = tempfile::tempdir()?;
    let input = handoff.path().join("probe.input");
    std::fs::write(&input, b"key")?;
    let declared_reads = serde_json::to_string(&[input.to_string_lossy()])?;
    let declared_writes = serde_json::to_string(&[handoff.path().to_string_lossy()])?;

    let output = run_in_sandbox_with_env(
        &worker,
        &SandboxPolicy::default(),
        &probe_args("filesystem_write_probe_fixture"),
        &[
            (SANDBOX_CHILD_ENV.to_owned(), "1".to_owned()),
            (
                docsight_core::SANDBOX_ARTIFACT_STAGE_ENV.to_owned(),
                handoff.path().to_string_lossy().into_owned(),
            ),
            (SANDBOX_READ_PATHS_ENV.to_owned(), declared_reads),
            (SANDBOX_WRITE_PATHS_ENV.to_owned(), declared_writes),
            (
                WRITE_PROBE_DIRECTORY_ENV.to_owned(),
                handoff.path().to_string_lossy().into_owned(),
            ),
            (
                WRITE_PROBE_INPUT_ENV.to_owned(),
                input.to_string_lossy().into_owned(),
            ),
            (
                WRITE_PROBE_DENIED_ENV.to_owned(),
                user_output_dir.path().to_string_lossy().into_owned(),
            ),
        ],
    )?;

    assert_eq!(
        output.exit_code,
        0,
        "worker unexpectedly gained write access to user output dir: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(handoff.path().join("probe.result"))?,
        WRITE_PROBE_CONTENT
    );
    assert!(!handoff.path().join("probe.partial").exists());
    assert!(!user_output_dir.path().join("probe.denied").exists());
    Ok(())
}

#[test]
#[ignore = "Invoked as a subprocess fixture by sandbox tests"]
fn filesystem_write_probe_fixture() -> Result<(), Box<dyn std::error::Error>> {
    require_child_sandbox()?;
    let (Some(directory), Some(input), Some(denied)) = (
        std::env::var_os(WRITE_PROBE_DIRECTORY_ENV).map(PathBuf::from),
        std::env::var_os(WRITE_PROBE_INPUT_ENV).map(PathBuf::from),
        std::env::var_os(WRITE_PROBE_DENIED_ENV).map(PathBuf::from),
    ) else {
        return Err("missing write probe environment".into());
    };
    std::fs::read(&input)?;
    let partial = directory.join("probe.partial");
    std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(&partial)?
        .write_all(WRITE_PROBE_CONTENT)?;
    std::fs::rename(&partial, directory.join("probe.result"))?;
    match std::fs::write(denied.join("probe.denied"), WRITE_PROBE_CONTENT) {
        Err(error) if access_denied(&error) => Ok(()),
        other => Err(format!("expected denied write access, got {other:?}").into()),
    }
}

#[test]
fn isolated_children_do_not_inherit_ambient_secrets() -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new(std::env::current_exe()?)
        .args(probe_args("environment_process_fixture"))
        .env("DOCSIGHT_TEST_AMBIENT_SECRET", "private-probe-value")
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("private-probe-value"));
    Ok(())
}

#[test]
#[ignore = "Invoked as a subprocess fixture by the environment isolation test"]
fn environment_process_fixture() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os(SANDBOX_CHILD_ENV).is_none() {
        assert!(std::env::var_os("DOCSIGHT_TEST_AMBIENT_SECRET").is_some());
        let probe_name = format!("docsight-denied-{}", std::process::id());
        let host_probe = std::env::temp_dir().join(&probe_name);
        let _ = std::fs::remove_file(&host_probe);
        let output = run_in_sandbox_with_env(
            &std::env::current_exe()?,
            &SandboxPolicy {
                isolated_temp_dir: false,
                ..SandboxPolicy::default()
            },
            &probe_args("environment_process_fixture"),
            &[
                (SANDBOX_CHILD_ENV.to_owned(), "1".to_owned()),
                ("DOCSIGHT_AMBIENT_PROBE_NAME".to_owned(), probe_name),
            ],
        )?;
        assert_eq!(
            output.exit_code,
            0,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !host_probe.exists(),
            "the sandboxed child modified host ambient temp"
        );
    } else {
        docsight_worker::apply_sandbox_limits_if_child()?;
        assert!(std::env::var_os("DOCSIGHT_TEST_AMBIENT_SECRET").is_none());
        let probe_name = std::env::var("DOCSIGHT_AMBIENT_PROBE_NAME")?;
        #[cfg(target_os = "windows")]
        let ambient_temp = Path::new(
            &std::env::var_os("LOCALAPPDATA")
                .ok_or_else(|| io::Error::other("LOCALAPPDATA is not set"))?,
        )
        .join("Temp");
        #[cfg(not(target_os = "windows"))]
        let ambient_temp = std::env::temp_dir();
        let forbidden = ambient_temp.join(probe_name);
        #[cfg(not(target_os = "windows"))]
        assert!(std::fs::write(forbidden, b"unauthorized write").is_err());
        #[cfg(target_os = "windows")]
        let _ = std::fs::write(forbidden, b"unauthorized write");
        #[cfg(target_os = "linux")]
        {
            let process = Command::new(std::env::current_exe()?)
                .arg("--help")
                .output();
            assert!(process.is_err());
        }
    }
    Ok(())
}
