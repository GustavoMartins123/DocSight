mod platform;

pub use platform::{OsPressureProbe, process_rss_bytes};

use docsight_core::{DocsightError, ResourceBudget};
use platform::{ProcessExit, SpawnRequest, worker_failure};
use serde::{Deserialize, Serialize};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const SANDBOX_CHILD_ENV: &str = "DOCSIGHT_SANDBOX_CHILD";
pub const SANDBOX_READ_PATHS_ENV: &str = "DOCSIGHT_SANDBOX_READ_PATHS";
pub const SANDBOX_WRITE_PATHS_ENV: &str = "DOCSIGHT_SANDBOX_WRITE_PATHS";
pub const SANDBOX_TEMP_PATH_ENV: &str = "DOCSIGHT_SANDBOX_TEMP_PATH";
pub const SANDBOX_POLICY_ENV: &str = "DOCSIGHT_SANDBOX_POLICY";

pub(crate) const WORKER_BACKEND: &str = "worker";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPolicy {
    pub max_memory_bytes: Option<u64>,
    pub cpu_timeout_secs: Option<u64>,
    pub wall_timeout_secs: Option<u64>,
    pub isolated_temp_dir: bool,
    pub max_output_bytes: Option<u64>,
}

impl SandboxPolicy {
    pub fn from_budget(budget: &ResourceBudget) -> Self {
        Self {
            max_memory_bytes: budget.max_memory_bytes,
            cpu_timeout_secs: budget.max_cpu_secs,
            wall_timeout_secs: budget.max_wall_secs,
            isolated_temp_dir: true,
            max_output_bytes: budget.max_output_bytes,
        }
    }
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self::from_budget(&ResourceBudget::default())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxLimitsReport {
    pub memory_enforced: bool,
    pub cpu_enforced: bool,
    pub network_isolated: bool,
    pub filesystem_isolated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxCapabilitiesReport {
    pub platform: &'static str,
    pub backend: &'static str,
    pub supported: bool,
    pub enforced_controls: Vec<&'static str>,
    pub advisory_controls: Vec<&'static str>,
    pub limits: SandboxLimitsReport,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentMemoryReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_rss_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_limit_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_current_bytes: Option<u64>,
    pub pressure_level: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveProcessLimitsReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address_space_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_time_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_files_limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cgroup_memory_max_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cgroup_cpu_quota_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cgroup_cpu_period_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows_in_job: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows_job_memory_limit_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows_app_container: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_max_memory_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_max_cpu_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_max_wall_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_max_output_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_max_document_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_max_pages: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TempDirProbeReport {
    pub writable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_disk_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_disk_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxProbeReport {
    pub available: bool,
    pub active: bool,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionEnvironmentReport {
    pub os: &'static str,
    pub arch: &'static str,
    pub logical_cpus: usize,
    pub in_sandbox_worker: bool,
    pub memory: EnvironmentMemoryReport,
    pub active_limits: ActiveProcessLimitsReport,
    pub temp_dir: TempDirProbeReport,
    pub sandbox_probe: SandboxProbeReport,
}

pub fn execution_environment(budget: &ResourceBudget) -> ExecutionEnvironmentReport {
    use docsight_core::{PressureLevel, PressureProbe};

    let in_sandbox_worker = std::env::var_os(SANDBOX_CHILD_ENV).is_some();
    let logical_cpus = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    let probe = OsPressureProbe::new();
    let memory = match probe.memory_snapshot() {
        Some(snapshot) => {
            let pressure_level = match snapshot.pressure_level() {
                PressureLevel::Normal => "normal",
                PressureLevel::Moderate => "moderate",
                PressureLevel::Elevated => "elevated",
                PressureLevel::Critical => "critical",
            };
            EnvironmentMemoryReport {
                total_bytes: Some(snapshot.total_bytes),
                available_bytes: Some(snapshot.available_bytes),
                process_rss_bytes: snapshot.process_rss_bytes,
                container_limit_bytes: snapshot.cgroup_limit_bytes,
                container_current_bytes: snapshot.cgroup_current_bytes,
                pressure_level: pressure_level.to_owned(),
            }
        }
        None => EnvironmentMemoryReport {
            total_bytes: None,
            available_bytes: None,
            process_rss_bytes: process_rss_bytes(std::process::id()),
            container_limit_bytes: None,
            container_current_bytes: None,
            pressure_level: "unknown".to_owned(),
        },
    };
    let os_limits = platform::probe_active_os_limits();
    let active_limits = ActiveProcessLimitsReport {
        address_space_bytes: os_limits.address_space_bytes,
        cpu_time_secs: os_limits.cpu_time_secs,
        open_files_limit: os_limits.open_files_limit,
        cgroup_memory_max_bytes: os_limits.cgroup_memory_max_bytes,
        cgroup_cpu_quota_us: os_limits.cgroup_cpu_quota_us,
        cgroup_cpu_period_us: os_limits.cgroup_cpu_period_us,
        windows_in_job: os_limits.windows_in_job,
        windows_job_memory_limit_bytes: os_limits.windows_job_memory_limit_bytes,
        windows_app_container: os_limits.windows_app_container,
        configured_max_memory_bytes: budget.max_memory_bytes,
        configured_max_cpu_secs: budget.max_cpu_secs,
        configured_max_wall_secs: budget.max_wall_secs,
        configured_max_output_bytes: budget.max_output_bytes,
        configured_max_document_bytes: budget.max_document_bytes,
        configured_max_pages: budget.max_pages,
    };
    let temp_path = std::env::temp_dir();
    let writable = tempfile::NamedTempFile::new_in(&temp_path).is_ok();
    let temp_disk = if in_sandbox_worker {
        None
    } else {
        probe.disk_snapshot(&temp_path)
    };
    let temp_dir = TempDirProbeReport {
        writable,
        free_disk_bytes: temp_disk.map(|snap| snap.available_bytes),
        total_disk_bytes: temp_disk.map(|snap| snap.total_bytes),
    };
    let sandbox_probe = platform::probe_sandbox_readiness(in_sandbox_worker);
    ExecutionEnvironmentReport {
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        logical_cpus,
        in_sandbox_worker,
        memory,
        active_limits,
        temp_dir,
        sandbox_probe,
    }
}

pub fn sandbox_capabilities() -> SandboxCapabilitiesReport {
    if cfg!(target_os = "linux") {
        SandboxCapabilitiesReport {
            platform: "linux",
            backend: "landlock+seccomp+rlimit",
            supported: true,
            enforced_controls: vec![
                "memory",
                "cpu",
                "network",
                "filesystem",
                "isolated_temp_directory",
                "bounded_output",
            ],
            advisory_controls: Vec::new(),
            limits: SandboxLimitsReport {
                memory_enforced: true,
                cpu_enforced: true,
                network_isolated: true,
                filesystem_isolated: true,
            },
        }
    } else if cfg!(target_os = "macos") {
        SandboxCapabilitiesReport {
            platform: "macos",
            backend: "seatbelt+watchdog+rlimit",
            supported: true,
            enforced_controls: vec![
                "memory",
                "cpu",
                "network",
                "filesystem",
                "isolated_temp_directory",
                "bounded_output",
            ],
            advisory_controls: vec!["memory_watchdog_polling"],
            limits: SandboxLimitsReport {
                memory_enforced: true,
                cpu_enforced: true,
                network_isolated: true,
                filesystem_isolated: true,
            },
        }
    } else if cfg!(target_os = "windows") {
        SandboxCapabilitiesReport {
            platform: "windows",
            backend: "appcontainer+job-object",
            supported: true,
            enforced_controls: vec![
                "memory",
                "cpu",
                "network",
                "filesystem",
                "isolated_temp_directory",
                "bounded_output",
            ],
            advisory_controls: Vec::new(),
            limits: SandboxLimitsReport {
                memory_enforced: true,
                cpu_enforced: true,
                network_isolated: true,
                filesystem_isolated: true,
            },
        }
    } else {
        SandboxCapabilitiesReport {
            platform: std::env::consts::OS,
            backend: "unsupported",
            supported: false,
            enforced_controls: Vec::new(),
            advisory_controls: Vec::new(),
            limits: SandboxLimitsReport {
                memory_enforced: false,
                cpu_enforced: false,
                network_isolated: false,
                filesystem_isolated: false,
            },
        }
    }
}

pub fn apply_sandbox_limits_if_child() -> Result<Option<SandboxLimitsReport>, DocsightError> {
    if std::env::var_os(SANDBOX_CHILD_ENV).is_none() {
        return Ok(None);
    }
    let policy = match std::env::var_os(SANDBOX_POLICY_ENV) {
        Some(value) => {
            let value = value.to_str().ok_or_else(|| {
                platform::sandbox_failure(format!("{SANDBOX_POLICY_ENV} is not valid UTF-8"))
            })?;
            serde_json::from_str(value).map_err(|error| {
                platform::sandbox_failure(format!("{SANDBOX_POLICY_ENV} is invalid: {error}"))
            })?
        }
        None => {
            return Err(platform::sandbox_failure(format!(
                "{SANDBOX_POLICY_ENV} is missing for a sandboxed worker"
            )));
        }
    };
    platform::apply_resource_limits(&policy).map(Some)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerOutput {
    pub exit_code: u8,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamOutput {
    pub exit_code: u8,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
}

const RELAY_WRITER_CAPACITY: usize = 64 * 1024;

pub struct IsolatedSession {
    child: platform::IsolatedChild,
    stdin: Option<platform::PipeWriter>,
    stdout: Option<platform::PipeReader>,
    stderr: Option<platform::PipeReader>,
    temp_guard: Option<tempfile::TempDir>,
    policy: SandboxPolicy,
    oom_before: Option<u64>,
}

impl IsolatedSession {
    pub fn pid(&self) -> u32 {
        self.child.pid()
    }

    pub fn take_stdin(&mut self) -> Option<platform::PipeWriter> {
        self.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<platform::PipeReader> {
        self.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<platform::PipeReader> {
        self.stderr.take()
    }

    pub fn temp_dir(&self) -> Option<&Path> {
        self.temp_guard.as_ref().map(tempfile::TempDir::path)
    }

    pub fn peak_memory_bytes(&self) -> Result<Option<u64>, DocsightError> {
        self.child.peak_memory_bytes()
    }

    pub fn live_memory_bytes(&self) -> Result<Option<u64>, DocsightError> {
        self.child.live_memory_bytes()
    }

    pub fn wipe_temp_dir(&self) -> Result<(), DocsightError> {
        let Some(temp_dir) = self.temp_dir() else {
            return Ok(());
        };
        wipe_directory_contents(temp_dir)
    }

    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<Option<u8>, DocsightError> {
        match self.child.wait_timeout(timeout)? {
            Some(exit) => map_process_exit(exit, &self.policy, self.oom_before).map(Some),
            None => Ok(None),
        }
    }

    pub fn terminate_and_cleanup(self) -> Result<(), DocsightError> {
        self.terminate_with_exit_status().map(|_| ())
    }

    pub fn terminate_with_exit_status(mut self) -> Result<Option<u8>, DocsightError> {
        self.stdin.take();
        self.stdout.take();
        self.stderr.take();
        let terminated = match self.child.try_wait() {
            Ok(Some(exit)) => map_process_exit(exit, &self.policy, self.oom_before).map(Some),
            Ok(None) => self.child.terminate().map(|()| None),
            Err(error) => {
                let terminate_result = self.child.terminate();
                Err(combine_cleanup_error(error, terminate_result))
            }
        };
        let cleanup = self.child.cleanup();
        finish_with_cleanup(terminated, cleanup)
    }

    pub fn wait_and_cleanup(mut self, timeout: Option<Duration>) -> Result<u8, DocsightError> {
        self.stdin.take();
        self.stdout.take();
        self.stderr.take();
        let wait_result = match timeout {
            Some(duration) => self.child.wait_timeout(duration),
            None => loop {
                match self.child.wait_timeout(Duration::from_secs(60)) {
                    Ok(Some(exit)) => break Ok(Some(exit)),
                    Ok(None) => continue,
                    Err(error) => break Err(error),
                }
            },
        };
        let result = match wait_result {
            Ok(Some(exit)) => map_process_exit(exit, &self.policy, self.oom_before),
            Ok(None) => {
                let terminated = self.child.terminate();
                let timeout_error =
                    worker_failure(wall_timeout_message(self.policy.wall_timeout_secs));
                match terminated {
                    Ok(()) => Err(timeout_error),
                    Err(error) => Err(worker_failure(format!("{timeout_error}; {error}"))),
                }
            }
            Err(error) => {
                let _ = self.child.terminate();
                Err(error)
            }
        };
        let cleanup = self.child.cleanup();
        finish_with_cleanup(result, cleanup)
    }
}

pub fn spawn_isolated_session(
    worker_exe: &Path,
    policy: &SandboxPolicy,
    args: &[String],
    extra_env: &[(String, String)],
) -> Result<IsolatedSession, DocsightError> {
    let (read_paths, write_paths) = sandbox_paths(args, extra_env)?;
    let mut environment = extra_env.to_vec();
    environment.push((
        SANDBOX_POLICY_ENV.to_owned(),
        serde_json::to_string(policy).map_err(|error| {
            platform::sandbox_failure(format!("failed to serialize the sandbox policy: {error}"))
        })?,
    ));
    let temp_guard = if policy.isolated_temp_dir {
        Some(tempfile::tempdir().map_err(|error| DocsightError::Io {
            path: PathBuf::from("<sandbox-temp>"),
            source: error,
        })?)
    } else {
        None
    };
    let oom_before = read_cgroup_oom_kill_count();
    let mut child = platform::spawn_isolated(
        &SpawnRequest {
            binary: worker_exe,
            args,
            environment: &environment,
            read_paths: &read_paths,
            write_paths: &write_paths,
            temp_dir: temp_guard.as_ref().map(tempfile::TempDir::path),
            interactive_stdin: true,
        },
        policy,
    )?;
    let stdin = match child.take_stdin() {
        Some(pipe) => pipe,
        None => {
            let _ = child.terminate();
            let cleanup = child.cleanup();
            return Err(combine_cleanup_error(
                worker_failure("isolated worker stdin pipe was not created"),
                cleanup,
            ));
        }
    };
    let stdout = match child.take_stdout() {
        Some(pipe) => pipe,
        None => {
            let _ = child.terminate();
            let cleanup = child.cleanup();
            return Err(combine_cleanup_error(
                worker_failure("isolated worker stdout pipe was not created"),
                cleanup,
            ));
        }
    };
    let stderr = match child.take_stderr() {
        Some(pipe) => pipe,
        None => {
            let _ = child.terminate();
            let cleanup = child.cleanup();
            return Err(combine_cleanup_error(
                worker_failure("isolated worker stderr pipe was not created"),
                cleanup,
            ));
        }
    };
    Ok(IsolatedSession {
        child,
        stdin: Some(stdin),
        stdout: Some(stdout),
        stderr: Some(stderr),
        temp_guard,
        policy: policy.clone(),
        oom_before,
    })
}

fn wipe_directory_contents(directory: &Path) -> Result<(), DocsightError> {
    let entries = std::fs::read_dir(directory).map_err(|source| DocsightError::Io {
        path: directory.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| DocsightError::Io {
            path: directory.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_type = std::fs::symlink_metadata(&path)
            .map_err(|source| DocsightError::Io {
                path: path.clone(),
                source,
            })?
            .file_type();
        if file_type.is_dir() && !file_type.is_symlink() {
            std::fs::remove_dir_all(&path).map_err(|source| DocsightError::Io {
                path: path.clone(),
                source,
            })?;
        } else {
            std::fs::remove_file(&path).map_err(|source| DocsightError::Io {
                path: path.clone(),
                source,
            })?;
        }
    }
    Ok(())
}

pub fn run_in_sandbox(
    worker_exe: &Path,
    policy: &SandboxPolicy,
    args: &[String],
) -> Result<WorkerOutput, DocsightError> {
    run_in_sandbox_with_env(worker_exe, policy, args, &[])
}

pub fn run_in_sandbox_with_env(
    worker_exe: &Path,
    policy: &SandboxPolicy,
    args: &[String],
    extra_env: &[(String, String)],
) -> Result<WorkerOutput, DocsightError> {
    let (read_paths, write_paths) = sandbox_paths(args, extra_env)?;
    let mut environment = extra_env.to_vec();
    environment.push((
        SANDBOX_POLICY_ENV.to_owned(),
        serde_json::to_string(policy).map_err(|error| {
            platform::sandbox_failure(format!("failed to serialize the sandbox policy: {error}"))
        })?,
    ));

    let temp_guard = if policy.isolated_temp_dir {
        Some(tempfile::tempdir().map_err(|error| DocsightError::Io {
            path: PathBuf::from("<sandbox-temp>"),
            source: error,
        })?)
    } else {
        None
    };

    let oom_before = read_cgroup_oom_kill_count();
    let mut child = platform::spawn_isolated(
        &SpawnRequest {
            binary: worker_exe,
            args,
            environment: &environment,
            read_paths: &read_paths,
            write_paths: &write_paths,
            temp_dir: temp_guard.as_ref().map(tempfile::TempDir::path),
            interactive_stdin: false,
        },
        policy,
    )?;

    let stdout = match child.take_stdout() {
        Some(pipe) => pipe,
        None => {
            let _ = child.terminate();
            let cleanup = child.cleanup();
            return Err(combine_cleanup_error(
                worker_failure("isolated worker stdout pipe was not created"),
                cleanup,
            ));
        }
    };
    let stderr = match child.take_stderr() {
        Some(pipe) => pipe,
        None => {
            let _ = child.terminate();
            let cleanup = child.cleanup();
            return Err(combine_cleanup_error(
                worker_failure("isolated worker stderr pipe was not created"),
                cleanup,
            ));
        }
    };
    let (done_sender, done_receiver) = sync_channel(2);
    let stdout_reader =
        match spawn_pipe_reader(stdout, policy.max_output_bytes, done_sender.clone()) {
            Ok(reader) => reader,
            Err(error) => {
                let _ = child.terminate();
                let cleanup = child.cleanup();
                return Err(combine_cleanup_error(error, cleanup));
            }
        };
    let stderr_reader = match spawn_pipe_reader(stderr, policy.max_output_bytes, done_sender) {
        Ok(reader) => reader,
        Err(error) => {
            let _ = child.terminate();
            let _ = stdout_reader.join();
            let cleanup = child.cleanup();
            return Err(combine_cleanup_error(error, cleanup));
        }
    };

    let timeout = policy.wall_timeout_secs.map(Duration::from_secs);
    let start = Instant::now();
    let exit = wait_for_sandbox_child(
        &mut child,
        &done_receiver,
        timeout,
        start,
        policy.wall_timeout_secs,
    );
    match exit {
        Ok(exit) => {
            let stdout = join_pipe_reader(stdout_reader, "stdout");
            let stderr = join_pipe_reader(stderr_reader, "stderr");
            let cleanup = child.cleanup();
            let result = stdout.and_then(|stdout| {
                stderr.and_then(|stderr| collect_output(exit, stdout, stderr, policy, oom_before))
            });
            finish_with_cleanup(result, cleanup)
        }
        Err(error) => {
            terminate_and_drain(child, stdout_reader, stderr_reader)?;
            Err(error)
        }
    }
}

pub fn run_in_sandbox_streaming(
    worker_exe: &Path,
    policy: &SandboxPolicy,
    args: &[String],
    stdout: impl Write + Send + 'static,
    stderr: impl Write + Send + 'static,
) -> Result<StreamOutput, DocsightError> {
    run_in_sandbox_streaming_with_env(worker_exe, policy, args, &[], stdout, stderr)
}

pub fn run_in_sandbox_streaming_with_env(
    worker_exe: &Path,
    policy: &SandboxPolicy,
    args: &[String],
    extra_env: &[(String, String)],
    stdout: impl Write + Send + 'static,
    stderr: impl Write + Send + 'static,
) -> Result<StreamOutput, DocsightError> {
    let (read_paths, write_paths) = sandbox_paths(args, extra_env)?;
    let mut environment = extra_env.to_vec();
    environment.push((
        SANDBOX_POLICY_ENV.to_owned(),
        serde_json::to_string(policy).map_err(|error| {
            platform::sandbox_failure(format!("failed to serialize the sandbox policy: {error}"))
        })?,
    ));
    let temp_guard = if policy.isolated_temp_dir {
        Some(tempfile::tempdir().map_err(|error| DocsightError::Io {
            path: PathBuf::from("<sandbox-temp>"),
            source: error,
        })?)
    } else {
        None
    };
    let oom_before = read_cgroup_oom_kill_count();
    let mut child = platform::spawn_isolated(
        &SpawnRequest {
            binary: worker_exe,
            args,
            environment: &environment,
            read_paths: &read_paths,
            write_paths: &write_paths,
            temp_dir: temp_guard.as_ref().map(tempfile::TempDir::path),
            interactive_stdin: false,
        },
        policy,
    )?;
    let stdout_pipe = match child.take_stdout() {
        Some(pipe) => pipe,
        None => {
            let _ = child.terminate();
            let cleanup = child.cleanup();
            return Err(combine_cleanup_error(
                worker_failure("isolated worker stdout pipe was not created"),
                cleanup,
            ));
        }
    };
    let stderr_pipe = match child.take_stderr() {
        Some(pipe) => pipe,
        None => {
            let _ = child.terminate();
            let cleanup = child.cleanup();
            return Err(combine_cleanup_error(
                worker_failure("isolated worker stderr pipe was not created"),
                cleanup,
            ));
        }
    };
    let budget = Arc::new(AtomicU64::new(0));
    let stdout_count = Arc::new(AtomicU64::new(0));
    let stderr_count = Arc::new(AtomicU64::new(0));
    let (event_sender, events) = sync_channel(4);
    let stdout_reader = match spawn_relay_reader(
        stdout_pipe,
        stdout,
        Arc::clone(&budget),
        policy.max_output_bytes,
        event_sender.clone(),
        Arc::clone(&stdout_count),
        "stdout",
    ) {
        Ok(reader) => reader,
        Err(error) => {
            let _ = child.terminate();
            let cleanup = child.cleanup();
            return Err(combine_cleanup_error(error, cleanup));
        }
    };
    let stderr_reader = match spawn_relay_reader(
        stderr_pipe,
        stderr,
        Arc::clone(&budget),
        policy.max_output_bytes,
        event_sender.clone(),
        Arc::clone(&stderr_count),
        "stderr",
    ) {
        Ok(reader) => reader,
        Err(error) => {
            let _ = child.terminate();
            let _ = stdout_reader.join();
            let cleanup = child.cleanup();
            return Err(combine_cleanup_error(error, cleanup));
        }
    };
    drop(event_sender);

    let timeout = policy.wall_timeout_secs.map(Duration::from_secs);
    let start = Instant::now();
    let mut failure = None;
    let mut open_streams = 2_usize;
    while open_streams > 0 && failure.is_none() {
        let recv_result = match timeout {
            Some(total) => {
                let Some(remaining) = total.checked_sub(start.elapsed()) else {
                    terminate_and_join_relays(child, stdout_reader, stderr_reader)?;
                    return Err(worker_failure(wall_timeout_message(
                        policy.wall_timeout_secs,
                    )));
                };
                if remaining.is_zero() {
                    terminate_and_join_relays(child, stdout_reader, stderr_reader)?;
                    return Err(worker_failure(wall_timeout_message(
                        policy.wall_timeout_secs,
                    )));
                }
                events.recv_timeout(remaining)
            }
            None => events.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match recv_result {
            Ok(RelayEvent::Ended) => {
                open_streams = open_streams.saturating_sub(1);
            }
            Ok(RelayEvent::LimitExceeded) => {
                failure = Some(StreamFailure::LimitExceeded);
            }
            Ok(RelayEvent::IoError(stream, error)) => {
                failure = Some(StreamFailure::IoError(stream, error));
            }
            Err(RecvTimeoutError::Timeout) => {
                terminate_and_join_relays(child, stdout_reader, stderr_reader)?;
                return Err(worker_failure(wall_timeout_message(
                    policy.wall_timeout_secs,
                )));
            }
            Err(RecvTimeoutError::Disconnected) => {
                open_streams = 0;
            }
        }
    }
    if let Some(failure) = failure {
        terminate_and_join_relays(child, stdout_reader, stderr_reader)?;
        return Err(stream_failure_to_error(failure, policy));
    }
    let exit_result = match timeout {
        Some(total) => {
            let remaining = total.checked_sub(start.elapsed()).unwrap_or(Duration::ZERO);
            child.wait_timeout(remaining)
        }
        None => loop {
            match child.wait_timeout(Duration::from_secs(60)) {
                Ok(Some(exit)) => break Ok(Some(exit)),
                Ok(None) => continue,
                Err(error) => break Err(error),
            }
        },
    };
    let exit = match exit_result {
        Ok(Some(exit)) => exit,
        Ok(None) => {
            terminate_and_join_relays(child, stdout_reader, stderr_reader)?;
            return Err(worker_failure(wall_timeout_message(
                policy.wall_timeout_secs,
            )));
        }
        Err(error) => {
            terminate_and_join_relays(child, stdout_reader, stderr_reader)?;
            return Err(error);
        }
    };
    let stdout_result = stdout_reader.join();
    let stderr_result = stderr_reader.join();
    let cleanup = child.cleanup();
    while let Ok(event) = events.try_recv()
        && failure.is_none()
    {
        match event {
            RelayEvent::Ended => {}
            RelayEvent::LimitExceeded => failure = Some(StreamFailure::LimitExceeded),
            RelayEvent::IoError(stream, error) => {
                failure = Some(StreamFailure::IoError(stream, error));
            }
        }
    }
    let result = if let Some(failure) = failure {
        Err(stream_failure_to_error(failure, policy))
    } else {
        join_relay_result(stdout_result, "stdout")
            .and_then(|()| join_relay_result(stderr_result, "stderr"))
            .and_then(|()| map_process_exit(exit, policy, oom_before))
            .map(|exit_code| StreamOutput {
                exit_code,
                stdout_bytes: stdout_count.load(Ordering::Acquire),
                stderr_bytes: stderr_count.load(Ordering::Acquire),
            })
    };
    finish_with_cleanup(result, cleanup)
}

fn wall_timeout_message(secs: Option<u64>) -> String {
    match secs {
        Some(limit) => format!("isolated worker exceeded its wall-clock limit of {limit} seconds"),
        None => "isolated worker exceeded its wall-clock limit".to_owned(),
    }
}

#[cfg(target_os = "windows")]
fn wait_for_sandbox_child(
    child: &mut platform::IsolatedChild,
    _done_receiver: &std::sync::mpsc::Receiver<()>,
    timeout: Option<Duration>,
    _start: Instant,
    wall_timeout_secs: Option<u64>,
) -> Result<ProcessExit, DocsightError> {
    match timeout {
        Some(limit) => child
            .wait_timeout(limit)?
            .ok_or_else(|| worker_failure(wall_timeout_message(wall_timeout_secs))),
        None => loop {
            if let Some(exit) = child.wait_timeout(Duration::from_secs(60))? {
                return Ok(exit);
            }
        },
    }
}

#[cfg(not(target_os = "windows"))]
fn wait_for_sandbox_child(
    child: &mut platform::IsolatedChild,
    done_receiver: &std::sync::mpsc::Receiver<()>,
    timeout: Option<Duration>,
    start: Instant,
    wall_timeout_secs: Option<u64>,
) -> Result<ProcessExit, DocsightError> {
    let mut open_streams = 2_usize;
    while open_streams > 0 {
        let recv_result = match timeout {
            Some(total) => {
                let remaining = total.checked_sub(start.elapsed()).unwrap_or(Duration::ZERO);
                if remaining.is_zero() {
                    return Err(worker_failure(wall_timeout_message(wall_timeout_secs)));
                }
                done_receiver.recv_timeout(remaining)
            }
            None => done_receiver
                .recv()
                .map_err(|_| RecvTimeoutError::Disconnected),
        };
        match recv_result {
            Ok(()) => {
                open_streams = open_streams.saturating_sub(1);
            }
            Err(RecvTimeoutError::Timeout) => {
                return Err(worker_failure(wall_timeout_message(wall_timeout_secs)));
            }
            Err(RecvTimeoutError::Disconnected) => {
                open_streams = 0;
            }
        }
    }
    match timeout {
        Some(total) => {
            let remaining = total.checked_sub(start.elapsed()).unwrap_or(Duration::ZERO);
            child
                .wait_timeout(remaining)?
                .ok_or_else(|| worker_failure(wall_timeout_message(wall_timeout_secs)))
        }
        None => loop {
            if let Some(exit) = child.wait_timeout(Duration::from_secs(60))? {
                return Ok(exit);
            }
        },
    }
}

enum RelayEvent {
    Ended,
    LimitExceeded,
    IoError(&'static str, io::Error),
}

enum StreamFailure {
    LimitExceeded,
    IoError(&'static str, io::Error),
}

fn stream_failure_to_error(failure: StreamFailure, policy: &SandboxPolicy) -> DocsightError {
    match failure {
        StreamFailure::LimitExceeded => output_limit(policy.max_output_bytes.unwrap_or(u64::MAX)),
        StreamFailure::IoError(stream, error) => DocsightError::Io {
            path: PathBuf::from(format!("<sandbox-{stream}>")),
            source: error,
        },
    }
}

fn spawn_relay_reader<R, W>(
    mut reader: R,
    writer: W,
    budget: Arc<AtomicU64>,
    limit: Option<u64>,
    events: SyncSender<RelayEvent>,
    counter: Arc<AtomicU64>,
    stream: &'static str,
) -> Result<std::thread::JoinHandle<io::Result<()>>, DocsightError>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    std::thread::Builder::new()
        .name(format!("docsight-{stream}-relay"))
        .spawn(move || {
            let mut buffered = BufWriter::with_capacity(RELAY_WRITER_CAPACITY, writer);
            let mut buffer = [0_u8; 16 * 1024];
            loop {
                let read = match reader.read(&mut buffer) {
                    Ok(read) => read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let _ = buffered.flush();
                        let _ = events.send(RelayEvent::IoError(stream, error));
                        return Ok(());
                    }
                };
                if read == 0 {
                    if let Err(error) = buffered.flush() {
                        let _ = events.send(RelayEvent::IoError(stream, error));
                        return Ok(());
                    }
                    let _ = events.send(RelayEvent::Ended);
                    return Ok(());
                }
                let read_u64 = u64::try_from(read)
                    .map_err(|_| io::Error::other("isolated output chunk length is unsupported"))?;
                if let Some(limit) = limit {
                    let accepted = budget
                        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                            current
                                .checked_add(read_u64)
                                .filter(|total| *total <= limit)
                        })
                        .is_ok();
                    if !accepted {
                        let _ = buffered.flush();
                        let _ = events.send(RelayEvent::LimitExceeded);
                        return Ok(());
                    }
                } else {
                    let _ = budget.fetch_add(read_u64, Ordering::AcqRel);
                }
                let chunk = &buffer[..read];
                let write_result = buffered.write_all(chunk).and_then(|()| {
                    if chunk.contains(&b'\n') {
                        buffered.flush()
                    } else {
                        Ok(())
                    }
                });
                if let Err(error) = write_result {
                    let _ = events.send(RelayEvent::IoError(stream, error));
                    return Ok(());
                }
                counter.fetch_add(read_u64, Ordering::AcqRel);
            }
        })
        .map_err(|error| DocsightError::BackendFailure {
            backend: WORKER_BACKEND.to_owned(),
            message: format!("failed to start isolated {stream} reader: {error}"),
        })
}

fn terminate_and_join_relays(
    mut child: platform::IsolatedChild,
    stdout: std::thread::JoinHandle<io::Result<()>>,
    stderr: std::thread::JoinHandle<io::Result<()>>,
) -> Result<(), DocsightError> {
    let terminated = child.terminate();
    let stdout_result = join_relay_result(stdout.join(), "stdout");
    let stderr_result = join_relay_result(stderr.join(), "stderr");
    let cleanup = child.cleanup();
    let combined = terminated.and(stdout_result).and(stderr_result);
    finish_with_cleanup(combined, cleanup)
}

fn finish_with_cleanup<T>(
    result: Result<T, DocsightError>,
    cleanup: Result<(), DocsightError>,
) -> Result<T, DocsightError> {
    match (result, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(error)) | (Err(error), Ok(())) => Err(error),
        (Err(primary), Err(cleanup_error)) => {
            Err(combine_cleanup_error(primary, Err(cleanup_error)))
        }
    }
}

fn combine_cleanup_error(
    primary: DocsightError,
    cleanup: Result<(), DocsightError>,
) -> DocsightError {
    match cleanup {
        Ok(()) => primary,
        Err(cleanup_error) => worker_failure(format!("{primary}; {cleanup_error}")),
    }
}

fn join_relay_result(
    result: std::thread::Result<io::Result<()>>,
    stream: &'static str,
) -> Result<(), DocsightError> {
    result
        .map_err(|_| worker_failure(format!("isolated {stream} reader panicked")))?
        .map_err(|error| DocsightError::Io {
            path: PathBuf::from(format!("<sandbox-{stream}>")),
            source: error,
        })
}

fn collect_output(
    exit: ProcessExit,
    stdout: BoundedPipeOutput,
    stderr: BoundedPipeOutput,
    policy: &SandboxPolicy,
    oom_before: Option<u64>,
) -> Result<WorkerOutput, DocsightError> {
    if let Some(limit) = policy.max_output_bytes {
        if stdout.exceeded || stderr.exceeded {
            return Err(output_limit(limit));
        }
        let total_output = stdout
            .bytes
            .len()
            .checked_add(stderr.bytes.len())
            .ok_or_else(|| output_limit(limit))?;
        let total_output = u64::try_from(total_output).map_err(|_| output_limit(limit))?;
        if total_output > limit {
            return Err(output_limit(limit));
        }
    }

    let exit_code = map_process_exit(exit, policy, oom_before)?;

    Ok(WorkerOutput {
        exit_code,
        stdout: stdout.bytes,
        stderr: stderr.bytes,
    })
}

#[cfg(unix)]
const UNIX_SIGKILL: i32 = libc::SIGKILL;
#[cfg(all(not(unix), test))]
const UNIX_SIGKILL: i32 = 9;

#[cfg(unix)]
const UNIX_SIGXCPU: i32 = libc::SIGXCPU;
#[cfg(all(not(unix), test))]
const UNIX_SIGXCPU: i32 = 24;

#[cfg(any(unix, test))]
fn classify_unix_signal(signal: i32, policy: &SandboxPolicy, oom_killed: bool) -> DocsightError {
    if signal == UNIX_SIGXCPU {
        let limit = policy.cpu_timeout_secs.unwrap_or(0);
        return DocsightError::ResourceLimit {
            resource: match policy.cpu_timeout_secs {
                Some(secs) => format!("isolated worker CPU time limit of {secs} seconds"),
                None => "isolated worker CPU time limit".to_owned(),
            },
            limit,
        };
    }
    if signal == UNIX_SIGKILL {
        if oom_killed && let Some(limit) = policy.max_memory_bytes {
            return DocsightError::ResourceLimit {
                resource: "isolated worker memory limit".to_owned(),
                limit,
            };
        }
        return worker_failure(format!(
            "isolated worker was terminated by SIGKILL (signal {signal}); possible memory limit (OOM) or external termination"
        ));
    }
    worker_failure(format!("isolated worker killed by signal {signal}"))
}

#[cfg(any(target_os = "linux", test))]
fn parse_cgroup_v2_path(proc_cgroup: &str) -> Option<&str> {
    for line in proc_cgroup.lines() {
        if let Some(raw_path) = line.strip_prefix("0::") {
            let relative = raw_path.trim_start_matches('/');
            if Path::new(relative)
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return None;
            }
            return Some(relative);
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_cgroup_oom_kill_count(memory_events: &str) -> Option<u64> {
    for line in memory_events.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("oom_kill") {
            return fields.next()?.parse::<u64>().ok();
        }
    }
    None
}

#[cfg(any(unix, test))]
fn oom_kill_increased(before: Option<u64>, after: Option<u64>) -> bool {
    matches!((before, after), (Some(prev), Some(curr)) if curr > prev)
}

#[cfg(target_os = "linux")]
fn read_cgroup_oom_kill_count() -> Option<u64> {
    let proc_cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let relative = parse_cgroup_v2_path(&proc_cgroup)?;
    let events_path = if relative.is_empty() {
        PathBuf::from("/sys/fs/cgroup/memory.events")
    } else {
        Path::new("/sys/fs/cgroup")
            .join(relative)
            .join("memory.events")
    };
    let events = std::fs::read_to_string(events_path).ok()?;
    parse_cgroup_oom_kill_count(&events)
}

#[cfg(not(target_os = "linux"))]
fn read_cgroup_oom_kill_count() -> Option<u64> {
    None
}

fn map_process_exit(
    exit: ProcessExit,
    policy: &SandboxPolicy,
    oom_before: Option<u64>,
) -> Result<u8, DocsightError> {
    match exit {
        #[cfg(unix)]
        ProcessExit::Signal(signal) => {
            let oom_killed = signal == UNIX_SIGKILL
                && oom_kill_increased(oom_before, read_cgroup_oom_kill_count());
            Err(classify_unix_signal(signal, policy, oom_killed))
        }
        #[cfg(target_os = "windows")]
        ProcessExit::Code(WINDOWS_JOB_QUOTA_EXIT_CODE) => {
            let _ = oom_before;
            Err(cpu_limit(policy))
        }
        ProcessExit::Code(code) if (0..=255).contains(&code) => {
            let _ = oom_before;
            Ok(code as u8)
        }
        ProcessExit::Code(_) => {
            let _ = oom_before;
            Err(worker_failure(
                "isolated worker terminated abnormally with non-standard code",
            ))
        }
    }
}

#[cfg(target_os = "windows")]
const WINDOWS_JOB_QUOTA_EXIT_CODE: i64 = 1816;

#[cfg(target_os = "windows")]
fn cpu_limit(policy: &SandboxPolicy) -> DocsightError {
    let message = match policy.cpu_timeout_secs {
        Some(secs) => format!("isolated worker exceeded its CPU time limit of {secs} seconds"),
        None => "isolated worker exceeded its CPU time limit".to_owned(),
    };
    worker_failure(message)
}

fn output_limit(limit: u64) -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "isolated worker output bytes".to_owned(),
        limit,
    }
}

fn sandbox_paths(
    args: &[String],
    extra_env: &[(String, String)],
) -> Result<(Vec<String>, Vec<String>), DocsightError> {
    let staged_artifacts = extra_env
        .iter()
        .any(|(key, value)| key == docsight_core::SANDBOX_ARTIFACT_STAGE_ENV && !value.is_empty());
    let mut read_paths = infer_read_paths(args);
    let mut write_paths = if staged_artifacts {
        Vec::new()
    } else {
        infer_write_paths(args)
    };
    for (key, value) in extra_env {
        if key == SANDBOX_READ_PATHS_ENV {
            read_paths.extend(declared_paths(SANDBOX_READ_PATHS_ENV, value)?);
        }
        if key == SANDBOX_WRITE_PATHS_ENV {
            write_paths.extend(declared_paths(SANDBOX_WRITE_PATHS_ENV, value)?);
        }
    }
    Ok((normalize_paths(read_paths), normalize_paths(write_paths)))
}

fn declared_paths(variable: &str, value: &str) -> Result<Vec<String>, DocsightError> {
    serde_json::from_str::<Vec<String>>(value)
        .map_err(|error| platform::sandbox_failure(format!("{variable} is invalid: {error}")))
}

fn infer_read_paths(args: &[String]) -> Vec<String> {
    args.iter()
        .filter(|argument| !argument.starts_with('-'))
        .filter_map(|argument| {
            let path = Path::new(argument);
            path.is_file()
                .then(|| path.canonicalize().ok())
                .flatten()
                .map(|path| path.to_string_lossy().into_owned())
        })
        .collect()
}

fn infer_write_paths(args: &[String]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut expects_path = false;
    for argument in args {
        if expects_path {
            paths.push(argument.clone());
            expects_path = false;
            continue;
        }
        if argument == "--out" || argument == "--out-dir" || argument == "--trace" {
            expects_path = true;
        } else if let Some(path) = argument.strip_prefix("--out=") {
            paths.push(path.to_owned());
        } else if let Some(path) = argument.strip_prefix("--out-dir=") {
            paths.push(path.to_owned());
        } else if let Some(path) = argument.strip_prefix("--trace=") {
            paths.push(path.to_owned());
        }
    }
    paths
}

fn normalize_paths(paths: Vec<String>) -> Vec<String> {
    let mut normalized = paths
        .into_iter()
        .filter_map(|path| {
            let path = PathBuf::from(path);
            path.canonicalize()
                .or_else(|_| path.parent().unwrap_or(Path::new(".")).canonicalize())
                .ok()
                .map(|path| path.to_string_lossy().into_owned())
        })
        .collect::<Vec<_>>();
    normalized.sort();
    normalized.dedup();
    normalized
}

struct BoundedPipeOutput {
    bytes: Vec<u8>,
    exceeded: bool,
}

fn spawn_pipe_reader<R>(
    mut reader: R,
    limit: Option<u64>,
    done: SyncSender<()>,
) -> Result<JoinHandle<io::Result<BoundedPipeOutput>>, DocsightError>
where
    R: Read + Send + 'static,
{
    let storage_limit = match limit {
        Some(limit) => {
            Some(usize::try_from(limit.saturating_add(1)).map_err(|_| output_limit(limit))?)
        }
        None => None,
    };
    Ok(std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut total = 0u64;
        let mut buffer = [0u8; 16 * 1024];
        loop {
            let read = match reader.read(&mut buffer) {
                Ok(read) => read,
                Err(error) => {
                    let _ = done.send(());
                    return Err(error);
                }
            };
            if read == 0 {
                break;
            }
            let read_u64 = u64::try_from(read).map_err(|_| {
                io::Error::other("worker pipe read length is outside the supported range")
            })?;
            total = total
                .checked_add(read_u64)
                .ok_or_else(|| io::Error::other("worker pipe output length overflowed"))?;
            match storage_limit {
                Some(cap) => {
                    if bytes.len() < cap {
                        let remaining = cap - bytes.len();
                        let keep = remaining.min(read);
                        bytes.extend_from_slice(&buffer[..keep]);
                    }
                }
                None => bytes.extend_from_slice(&buffer[..read]),
            }
        }
        let _ = done.send(());
        Ok(BoundedPipeOutput {
            bytes,
            exceeded: limit.is_some_and(|cap| total > cap),
        })
    }))
}

fn join_pipe_reader(
    reader: JoinHandle<io::Result<BoundedPipeOutput>>,
    stream: &str,
) -> Result<BoundedPipeOutput, DocsightError> {
    reader
        .join()
        .map_err(|_| {
            worker_failure(format!(
                "isolated worker {stream} reader terminated unexpectedly"
            ))
        })?
        .map_err(|error| {
            worker_failure(format!("failed to read isolated worker {stream}: {error}"))
        })
}

fn terminate_and_drain(
    mut child: platform::IsolatedChild,
    stdout_reader: JoinHandle<io::Result<BoundedPipeOutput>>,
    stderr_reader: JoinHandle<io::Result<BoundedPipeOutput>>,
) -> Result<(), DocsightError> {
    let terminated = child.terminate();
    let stdout = join_pipe_reader(stdout_reader, "stdout");
    let stderr = join_pipe_reader(stderr_reader, "stderr");
    let cleanup = child.cleanup();
    let combined = terminated.and(stdout).and(stderr).map(|_| ());
    finish_with_cleanup(combined, cleanup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct BufferSink(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for BufferSink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .map_err(|_| io::Error::other("sink lock poisoned"))?
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct GatedReader {
        first: bool,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl Read for GatedReader {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if self.first {
                self.first = false;
                bytes[0] = b'x';
                bytes[1] = b'\n';
                return Ok(2);
            }
            self.release
                .recv()
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "reader gate closed"))?;
            Ok(0)
        }
    }

    struct NotifySink {
        state: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl Write for NotifySink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let (lock, condition) = &*self.state;
            let mut written = lock
                .lock()
                .map_err(|_| io::Error::other("sink lock poisoned"))?;
            *written = true;
            condition.notify_all();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct FailingSink;

    impl Write for FailingSink {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "sink closed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn streaming_relay_forwards_and_flushes_before_eof() -> Result<(), Box<dyn std::error::Error>> {
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = BufferSink(Arc::clone(&bytes));
        let budget = Arc::new(AtomicU64::new(0));
        let count = Arc::new(AtomicU64::new(0));
        let (sender, receiver) = sync_channel(2);
        let reader = spawn_relay_reader(
            io::Cursor::new(b"abc".to_vec()),
            sink,
            budget,
            Some(10),
            sender,
            count,
            "stdout",
        )?;
        reader.join().map_err(|_| "reader panicked")??;
        assert!(matches!(receiver.recv()?, RelayEvent::Ended));
        assert_eq!(&*bytes.lock().map_err(|_| "sink lock poisoned")?, b"abc");
        Ok(())
    }

    #[test]
    fn streaming_relay_does_not_wait_for_reader_eof() -> Result<(), Box<dyn std::error::Error>> {
        let state = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let (release_sender, release) = std::sync::mpsc::channel();
        let (sender, receiver) = sync_channel(2);
        let reader = spawn_relay_reader(
            GatedReader {
                first: true,
                release,
            },
            NotifySink {
                state: Arc::clone(&state),
            },
            Arc::new(AtomicU64::new(0)),
            Some(10),
            sender,
            Arc::new(AtomicU64::new(0)),
            "stdout",
        )?;
        let (lock, condition) = &*state;
        let written = lock.lock().map_err(|_| "sink lock poisoned")?;
        let (written, timeout) = condition
            .wait_timeout_while(written, std::time::Duration::from_secs(1), |written| {
                !*written
            })
            .map_err(|_| "sink lock poisoned")?;
        assert!(*written);
        assert!(!timeout.timed_out());
        drop(written);
        release_sender.send(())?;
        reader.join().map_err(|_| "reader panicked")??;
        assert!(matches!(receiver.recv()?, RelayEvent::Ended));
        Ok(())
    }

    #[test]
    fn streaming_relay_enforces_one_shared_budget() -> Result<(), Box<dyn std::error::Error>> {
        let budget = Arc::new(AtomicU64::new(0));
        let (sender, receiver) = sync_channel(4);
        let first = spawn_relay_reader(
            io::Cursor::new(b"ab".to_vec()),
            BufferSink(Arc::new(std::sync::Mutex::new(Vec::new()))),
            Arc::clone(&budget),
            Some(3),
            sender.clone(),
            Arc::new(AtomicU64::new(0)),
            "stdout",
        )?;
        first.join().map_err(|_| "reader panicked")??;
        let second = spawn_relay_reader(
            io::Cursor::new(b"cd".to_vec()),
            BufferSink(Arc::new(std::sync::Mutex::new(Vec::new()))),
            Arc::clone(&budget),
            Some(3),
            sender,
            Arc::new(AtomicU64::new(0)),
            "stderr",
        )?;
        second.join().map_err(|_| "reader panicked")??;
        assert!(matches!(receiver.recv()?, RelayEvent::Ended));
        assert!(matches!(receiver.recv()?, RelayEvent::LimitExceeded));
        Ok(())
    }

    struct CountingSink {
        bytes: Arc<std::sync::Mutex<Vec<u8>>>,
        writes: Arc<AtomicU64>,
    }

    impl Write for CountingSink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.writes.fetch_add(1, Ordering::AcqRel);
            self.bytes
                .lock()
                .map_err(|_| io::Error::other("sink lock poisoned"))?
                .extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn streaming_relay_coalesces_raw_chunks_in_64k_buffer() -> Result<(), Box<dyn std::error::Error>>
    {
        let payload = vec![b'a'; 48 * 1024];
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let writes = Arc::new(AtomicU64::new(0));
        let (sender, receiver) = sync_channel(2);
        let reader = spawn_relay_reader(
            io::Cursor::new(payload.clone()),
            CountingSink {
                bytes: Arc::clone(&bytes),
                writes: Arc::clone(&writes),
            },
            Arc::new(AtomicU64::new(0)),
            Some(64 * 1024),
            sender,
            Arc::new(AtomicU64::new(0)),
            "stdout",
        )?;
        reader.join().map_err(|_| "reader panicked")??;
        assert!(matches!(receiver.recv()?, RelayEvent::Ended));
        assert_eq!(writes.load(Ordering::Acquire), 1);
        assert_eq!(*bytes.lock().map_err(|_| "sink lock poisoned")?, payload);
        Ok(())
    }

    #[test]
    fn wipe_directory_contents_clears_nested_entries_and_preserves_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let nested = dir.path().join("sub");
        std::fs::create_dir(&nested)?;
        std::fs::write(dir.path().join("a.tmp"), b"a")?;
        std::fs::write(nested.join("b.tmp"), b"b")?;
        wipe_directory_contents(dir.path())?;
        assert!(dir.path().is_dir());
        assert!(std::fs::read_dir(dir.path())?.next().is_none());
        Ok(())
    }

    #[test]
    fn streaming_relay_reports_sink_failure() -> Result<(), Box<dyn std::error::Error>> {
        let (sender, receiver) = sync_channel(2);
        let reader = spawn_relay_reader(
            io::Cursor::new(b"abc".to_vec()),
            FailingSink,
            Arc::new(AtomicU64::new(0)),
            Some(10),
            sender,
            Arc::new(AtomicU64::new(0)),
            "stdout",
        )?;
        reader.join().map_err(|_| "reader panicked")??;
        assert!(matches!(receiver.recv()?, RelayEvent::IoError(_, _)));
        Ok(())
    }

    #[test]
    fn infers_all_explicit_artifact_write_paths() -> Result<(), DocsightError> {
        let directory = tempfile::tempdir().map_err(|error| DocsightError::Io {
            path: PathBuf::from("<test>"),
            source: error,
        })?;
        let output = directory.path().join("output");
        let trace = directory.path().join("trace");
        let args = [
            "render".to_owned(),
            "input.pdf".to_owned(),
            "--out".to_owned(),
            output.display().to_string(),
            "--trace".to_owned(),
            trace.display().to_string(),
        ];
        let (_, writes) = sandbox_paths(&args, &[])?;
        let canonical = directory
            .path()
            .canonicalize()
            .map_err(|source| DocsightError::Io {
                path: directory.path().to_owned(),
                source,
            })?;
        assert_eq!(writes, vec![canonical.display().to_string()]);
        Ok(())
    }

    #[test]
    fn staged_artifacts_exclude_output_directories_from_worker_write_paths()
    -> Result<(), DocsightError> {
        let output_dir = tempfile::tempdir().map_err(|error| DocsightError::Io {
            path: PathBuf::from("<output>"),
            source: error,
        })?;
        let stage_dir = tempfile::tempdir().map_err(|error| DocsightError::Io {
            path: PathBuf::from("<stage>"),
            source: error,
        })?;
        let output = output_dir.path().join("page.png");
        let trace = output_dir.path().join("page.trace");
        let stage = stage_dir
            .path()
            .canonicalize()
            .map_err(|source| DocsightError::Io {
                path: stage_dir.path().to_owned(),
                source,
            })?;
        let stage_text = stage.display().to_string();
        let grants = serde_json::to_string(&[&stage_text]).map_err(|error| {
            platform::sandbox_failure(format!("failed to serialize test grants: {error}"))
        })?;
        let args = [
            "render".to_owned(),
            "input.pdf".to_owned(),
            "--out".to_owned(),
            output.display().to_string(),
            "--trace".to_owned(),
            trace.display().to_string(),
        ];
        let env = [
            (
                docsight_core::SANDBOX_ARTIFACT_STAGE_ENV.to_owned(),
                stage_text.clone(),
            ),
            (SANDBOX_WRITE_PATHS_ENV.to_owned(), grants),
        ];
        let (_, writes) = sandbox_paths(&args, &env)?;
        assert_eq!(writes, vec![stage_text]);
        Ok(())
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn maps_windows_job_quota_exit_code_to_cpu_limit() -> Result<(), Box<dyn std::error::Error>> {
        let policy = SandboxPolicy {
            cpu_timeout_secs: Some(7),
            ..SandboxPolicy::default()
        };
        let mapped = map_process_exit(
            ProcessExit::Code(WINDOWS_JOB_QUOTA_EXIT_CODE),
            &policy,
            None,
        );
        let Err(err) = mapped else {
            return Err("expected CPU quota error".into());
        };
        assert_eq!(err.exit_code(), 30);
        assert!(err.to_string().contains("CPU time limit of 7 seconds"));
        Ok(())
    }

    #[test]
    fn classifies_unix_signals_accurately() {
        let policy = SandboxPolicy {
            max_memory_bytes: Some(256 * 1024 * 1024),
            cpu_timeout_secs: Some(5),
            ..SandboxPolicy::default()
        };

        let xcpu = classify_unix_signal(UNIX_SIGXCPU, &policy, false);
        assert!(matches!(
            xcpu,
            DocsightError::ResourceLimit { limit: 5, .. }
        ));
        assert_eq!(xcpu.exit_code(), 13);
        assert!(xcpu.to_string().contains("CPU time limit of 5 seconds"));

        let oom = classify_unix_signal(UNIX_SIGKILL, &policy, true);
        assert!(matches!(
            oom,
            DocsightError::ResourceLimit { limit, .. } if Some(limit) == policy.max_memory_bytes
        ));
        assert_eq!(oom.exit_code(), 13);
        assert!(oom.to_string().contains("memory limit"));
        assert!(!oom.to_string().contains("CPU time limit"));

        let sigkill_unknown = classify_unix_signal(UNIX_SIGKILL, &policy, false);
        assert!(matches!(
            sigkill_unknown,
            DocsightError::BackendFailure { .. }
        ));
        assert_eq!(sigkill_unknown.exit_code(), 30);
        assert!(sigkill_unknown.to_string().contains("SIGKILL"));
        assert!(!sigkill_unknown.to_string().contains("CPU time limit"));

        for signal in [15_i32, 11_i32] {
            let error = classify_unix_signal(signal, &policy, false);
            assert!(matches!(error, DocsightError::BackendFailure { .. }));
            assert_eq!(error.exit_code(), 30);
            assert!(error.to_string().contains(&format!("signal {signal}")));
            assert!(!error.to_string().contains("CPU time limit"));
        }
    }

    #[test]
    fn parses_cgroup_v2_oom_events() {
        assert_eq!(parse_cgroup_v2_path("0::/\n"), Some(""));
        assert_eq!(
            parse_cgroup_v2_path("12:memory:/legacy\n0::/user.slice/app.scope\n"),
            Some("user.slice/app.scope")
        );
        assert_eq!(parse_cgroup_v2_path("0::/../escape\n"), None);
        assert_eq!(parse_cgroup_v2_path("1:name=systemd:/x\n"), None);

        let events = "low 0\nhigh 3\nmax 1\noom 2\noom_kill 7\n";
        assert_eq!(parse_cgroup_oom_kill_count(events), Some(7));
        assert_eq!(parse_cgroup_oom_kill_count("low 0\noom 1\n"), None);
        assert_eq!(parse_cgroup_oom_kill_count("oom_kill invalid\n"), None);

        assert!(oom_kill_increased(Some(2), Some(3)));
        assert!(!oom_kill_increased(Some(3), Some(3)));
        assert!(!oom_kill_increased(Some(4), Some(3)));
        assert!(!oom_kill_increased(None, Some(1)));
        assert!(!oom_kill_increased(Some(0), None));
    }
}
