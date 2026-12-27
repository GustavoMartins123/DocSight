#![allow(unsafe_code)]

use super::{PipeReader, PipeWriter, ProcessExit, SpawnRequest, sandbox_failure, worker_failure};
use crate::{SandboxLimitsReport, SandboxPolicy};
use docsight_core::DocsightError;
use std::ffi::{OsStr, OsString, c_void};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE,
    HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation, WAIT_ABANDONED,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ACCESS_MODE, EXPLICIT_ACCESS_W, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE, REVOKE_ACCESS,
    SE_FILE_OBJECT, SET_ACCESS, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID,
    TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeleteAppContainerProfile,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    CONTAINER_INHERIT_ACE, CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, FreeSid,
    GENERIC_MAPPING, GetAce, GetAclInformation, GetTokenInformation, INHERIT_ONLY_ACE, IsValidSid,
    MapGenericMask, OBJECT_INHERIT_ACE, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    SECURITY_CAPABILITIES, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TokenCapabilities,
    TokenIsAppContainer, WinBuiltinAnyPackageSid, WinWorldSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DELETE, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_EXECUTE,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOB_OBJECT_LIMIT_PROCESS_TIME,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateMutexW, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, InitializeProcThreadAttributeList, OpenProcessToken,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
    PROCESS_INFORMATION, ReleaseMutex, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

const CONTAINER_NAME_PREFIX: &str = "DocSight.Sandbox";
const ACCESS_CONTROL_LOCK_NAME: &str = r"Local\DocSight.Sandbox.AccessControl";
const ACCESS_CONTROL_LOCK_TIMEOUT_MS: u32 = 30_000;
const HUNDRED_NANOSECONDS_PER_SECOND: u64 = 10_000_000;
const REQUIRED_JOB_LIMITS: u32 =
    JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
const WRITE_ACCESS: u32 = FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE;
const BINARY_ACCESS: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
const DIRECTORY_INHERITANCE: u32 = CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE;
const ACE_TYPE_ACCESS_ALLOWED: u8 = 0;
const ACE_TYPE_ACCESS_DENIED: u8 = 1;
const FILE_GENERIC_MAPPING: GENERIC_MAPPING = GENERIC_MAPPING {
    GenericRead: FILE_GENERIC_READ,
    GenericWrite: FILE_GENERIC_WRITE,
    GenericExecute: FILE_GENERIC_EXECUTE,
    GenericAll: FILE_ALL_ACCESS,
};

static CONTAINER_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub fn apply_resource_limits(policy: &SandboxPolicy) -> Result<SandboxLimitsReport, DocsightError> {
    let confinement = query_container_confinement()?;
    if !confinement.app_container {
        return Err(sandbox_failure(
            "the isolated worker is not running inside an AppContainer",
        ));
    }
    if confinement.capability_count != 0 {
        return Err(sandbox_failure(format!(
            "the isolated worker AppContainer declares {} capabilities instead of none",
            confinement.capability_count
        )));
    }
    let job = query_job_limits()?;
    let memory_enforced = match policy.max_memory_bytes {
        Some(limit) => {
            job.limit_flags & JOB_OBJECT_LIMIT_PROCESS_MEMORY != 0
                && job.memory_limit >= 1
                && job.memory_limit <= limit
        }
        None => false,
    };
    let cpu_enforced = match policy.cpu_timeout_secs {
        Some(secs) => {
            let expected_cpu = secs.saturating_mul(HUNDRED_NANOSECONDS_PER_SECOND);
            job.limit_flags & JOB_OBJECT_LIMIT_PROCESS_TIME != 0
                && job.cpu_limit >= 1
                && job.cpu_limit <= expected_cpu
        }
        None => false,
    };
    let report = SandboxLimitsReport {
        memory_enforced,
        cpu_enforced,
        network_isolated: true,
        filesystem_isolated: true,
    };
    if job.limit_flags & REQUIRED_JOB_LIMITS != REQUIRED_JOB_LIMITS {
        return Err(sandbox_failure(
            "the isolated worker job object does not enforce required process limits",
        ));
    }
    if (policy.max_memory_bytes.is_some() && !report.memory_enforced)
        || (policy.cpu_timeout_secs.is_some() && !report.cpu_enforced)
    {
        return Err(sandbox_failure(
            "the isolated worker job object limits do not match the requested sandbox policy",
        ));
    }
    Ok(report)
}

struct ContainerConfinement {
    app_container: bool,
    capability_count: u32,
}

fn query_container_confinement() -> Result<ContainerConfinement, DocsightError> {
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(sandbox_failure(format!(
            "failed to open the isolated worker process token: {}",
            last_error()
        )));
    }
    let token = OwnedHandle::new(token);
    let mut app_container: u32 = 0;
    let mut returned: u32 = 0;
    if unsafe {
        GetTokenInformation(
            token.raw(),
            TokenIsAppContainer,
            &mut app_container as *mut u32 as *mut c_void,
            u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4),
            &mut returned,
        )
    } == 0
    {
        return Err(sandbox_failure(format!(
            "failed to query the isolated worker AppContainer state: {}",
            last_error()
        )));
    }
    let mut capability_bytes: u32 = 0;
    unsafe {
        GetTokenInformation(
            token.raw(),
            TokenCapabilities,
            std::ptr::null_mut(),
            0,
            &mut capability_bytes,
        )
    };
    let mut buffer = vec![0u8; usize::try_from(capability_bytes).unwrap_or_default().max(4)];
    let capacity = u32::try_from(buffer.len())
        .map_err(|_| sandbox_failure("the AppContainer capability list is too large"))?;
    if unsafe {
        GetTokenInformation(
            token.raw(),
            TokenCapabilities,
            buffer.as_mut_ptr() as *mut c_void,
            capacity,
            &mut capability_bytes,
        )
    } == 0
    {
        return Err(sandbox_failure(format!(
            "failed to query the isolated worker AppContainer capabilities: {}",
            last_error()
        )));
    }
    let count_bytes: [u8; 4] = buffer
        .get(..4)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| sandbox_failure("the AppContainer capability list is malformed"))?;
    Ok(ContainerConfinement {
        app_container: app_container != 0,
        capability_count: u32::from_ne_bytes(count_bytes),
    })
}

struct JobLimits {
    memory_limit: u64,
    cpu_limit: u64,
    limit_flags: u32,
}

fn query_job_limits() -> Result<JobLimits, DocsightError> {
    let mut in_job = 0;
    if unsafe { IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) } == 0 {
        return Err(sandbox_failure(format!(
            "failed to query the isolated worker job membership: {}",
            last_error()
        )));
    }
    if in_job == 0 {
        return Err(sandbox_failure(
            "the isolated worker is not assigned to a job object",
        ));
    }
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    let mut returned = 0u32;
    let size = u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
        .map_err(|_| sandbox_failure("the job object limit structure is too large"))?;
    if unsafe {
        QueryInformationJobObject(
            std::ptr::null_mut(),
            JobObjectExtendedLimitInformation,
            &mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *mut c_void,
            size,
            &mut returned,
        )
    } == 0
    {
        return Err(sandbox_failure(format!(
            "failed to query the isolated worker job limits: {}",
            last_error()
        )));
    }
    Ok(JobLimits {
        memory_limit: u64::try_from(limits.ProcessMemoryLimit).unwrap_or(u64::MAX),
        cpu_limit: u64::try_from(limits.BasicLimitInformation.PerProcessUserTimeLimit)
            .unwrap_or_default(),
        limit_flags: limits.BasicLimitInformation.LimitFlags,
    })
}

pub struct IsolatedChild {
    pid: u32,
    process: OwnedHandle,
    thread: OwnedHandle,
    job: OwnedHandle,
    null_stdin: Option<OwnedHandle>,
    stdin: Option<std::fs::File>,
    stdout: Option<std::fs::File>,
    stderr: Option<std::fs::File>,
    confinement: Confinement,
}

pub fn spawn_isolated(
    request: &SpawnRequest<'_>,
    policy: &SandboxPolicy,
) -> Result<IsolatedChild, DocsightError> {
    let mut confinement = Confinement::new(AppContainer::create()?);
    let mut child = match prepare_and_start(request, policy, &mut confinement) {
        Ok(child) => child,
        Err(error) => return Err(combine_cleanup_error(error, confinement.revoke())),
    };
    let stdin = child.take_stdin();
    let stdout = child.take_stdout();
    let stderr = child.take_stderr();
    Ok(IsolatedChild {
        pid: child.pid,
        process: child.process,
        thread: child.thread,
        job: child.job,
        null_stdin: child.null_stdin,
        stdin,
        stdout,
        stderr,
        confinement,
    })
}

fn prepare_and_start(
    request: &SpawnRequest<'_>,
    policy: &SandboxPolicy,
    confinement: &mut Confinement,
) -> Result<ConfinedProcess, DocsightError> {
    if !has_any_package_access(request.binary, BINARY_ACCESS)? {
        confinement.grant_binary(request.binary, BINARY_ACCESS)?;
    }
    for path in request.read_paths {
        let path = Path::new(path);
        let inheritance = if path.is_dir() {
            DIRECTORY_INHERITANCE
        } else {
            0
        };
        confinement.grant(path, FILE_GENERIC_READ, inheritance)?;
    }
    for path in request.write_paths {
        confinement.grant(
            &writable_directory(Path::new(path))?,
            WRITE_ACCESS,
            DIRECTORY_INHERITANCE,
        )?;
    }
    if let Some(temp_dir) = request.temp_dir {
        confinement.grant(temp_dir, WRITE_ACCESS, DIRECTORY_INHERITANCE)?;
    }

    ConfinedProcess::start(request, policy, confinement.container())
}

fn combine_cleanup_error(
    primary: DocsightError,
    cleanup: Result<(), DocsightError>,
) -> DocsightError {
    match cleanup {
        Ok(()) => primary,
        Err(cleanup_error) => sandbox_failure(format!("{primary}; {cleanup_error}")),
    }
}

struct Confinement {
    container: AppContainer,
    granted: Vec<PathBuf>,
}

impl Confinement {
    fn new(container: AppContainer) -> Self {
        Self {
            container,
            granted: Vec::new(),
        }
    }

    fn container(&self) -> &AppContainer {
        &self.container
    }

    fn grant(&mut self, path: &Path, access: u32, inheritance: u32) -> Result<(), DocsightError> {
        set_path_access(path, self.container.sid(), access, inheritance, SET_ACCESS)?;
        self.granted.push(path.to_path_buf());
        Ok(())
    }

    fn grant_binary(&mut self, path: &Path, access: u32) -> Result<(), DocsightError> {
        match set_path_access_raw(path, self.container.sid(), access, 0, SET_ACCESS) {
            Ok(()) => {
                self.granted.push(path.to_path_buf());
                Ok(())
            }
            Err((ERROR_ACCESS_DENIED, _)) => Err(sandbox_failure(format!(
                "cannot grant AppContainer read and execute access to {} (error {ERROR_ACCESS_DENIED}: access denied); grant 'ALL APPLICATION PACKAGES' (S-1-15-2-1) Read & Execute permission on the executable or its install directory",
                path.display()
            ))),
            Err((_, error)) => Err(error),
        }
    }

    fn revoke(mut self) -> Result<(), DocsightError> {
        self.revoke_remaining()
    }

    fn revoke_remaining(&mut self) -> Result<(), DocsightError> {
        let mut failures = Vec::new();
        for path in std::mem::take(&mut self.granted) {
            if let Err(error) = set_path_access(&path, self.container.sid(), 0, 0, REVOKE_ACCESS) {
                failures.push(error.to_string());
            }
        }
        self.container.release();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(sandbox_failure(format!(
                "failed to revoke sandbox access control entries: {}",
                failures.join("; ")
            )))
        }
    }
}

impl Drop for Confinement {
    fn drop(&mut self) {
        let _ = self.revoke_remaining();
    }
}

struct ConfinedProcess {
    pid: u32,
    process: OwnedHandle,
    thread: OwnedHandle,
    job: OwnedHandle,
    null_stdin: Option<OwnedHandle>,
    stdin: Option<std::fs::File>,
    stdout: Option<std::fs::File>,
    stderr: Option<std::fs::File>,
}

impl ConfinedProcess {
    fn start(
        request: &SpawnRequest<'_>,
        policy: &SandboxPolicy,
        container: &AppContainer,
    ) -> Result<Self, DocsightError> {
        let (stdout_reader, stdout_writer) = create_pipe()?;
        let (stderr_reader, stderr_writer) = create_pipe()?;
        let (stdin_read_raw, stdin_reader_guard, stdin_writer_guard, null_stdin) =
            if request.interactive_stdin {
                let (reader, writer) = create_pipe_for_child_stdin()?;
                let raw = reader.raw();
                (raw, Some(reader), Some(writer), None)
            } else {
                let null_device = open_null_device()?;
                let raw = null_device.raw();
                (raw, None, None, Some(null_device))
            };

        let mut inherited_handles = [stdin_read_raw, stdout_writer.raw(), stderr_writer.raw()];
        let mut attributes = ProcThreadAttributeList::with_capacity(2)?;
        let mut capabilities = SECURITY_CAPABILITIES {
            AppContainerSid: container.sid(),
            Capabilities: std::ptr::null_mut(),
            CapabilityCount: 0,
            Reserved: 0,
        };
        attributes.set_security_capabilities(&mut capabilities)?;
        attributes.set_handle_list(&mut inherited_handles)?;

        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = u32::try_from(std::mem::size_of::<STARTUPINFOEXW>())
            .map_err(|_| sandbox_failure("the process startup structure is too large"))?;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = stdin_read_raw;
        startup.StartupInfo.hStdOutput = stdout_writer.raw();
        startup.StartupInfo.hStdError = stderr_writer.raw();
        startup.lpAttributeList = attributes.raw();

        let mut command_line = command_line(request.binary, request.args)?;
        let mut environment = environment_block(&request.child_environment()?)?;
        let mut information = PROCESS_INFORMATION::default();
        let created = unsafe {
            CreateProcessW(
                std::ptr::null(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
                environment.as_mut_ptr() as *const c_void,
                std::ptr::null(),
                &startup.StartupInfo,
                &mut information,
            )
        };
        if created == 0 {
            return Err(worker_failure(format!(
                "failed to spawn isolated worker {}: {}",
                request.binary.display(),
                last_error()
            )));
        }
        let process = OwnedHandle::new(information.hProcess);
        let thread = OwnedHandle::new(information.hThread);
        let pid = information.dwProcessId;

        let job = create_job(policy)?;
        if unsafe { AssignProcessToJobObject(job.raw(), process.raw()) } == 0 {
            let error = last_error();
            unsafe { TerminateProcess(process.raw(), 1) };
            return Err(sandbox_failure(format!(
                "failed to assign the isolated worker to its job object: {error}"
            )));
        }
        if unsafe { ResumeThread(thread.raw()) } == u32::MAX {
            let error = last_error();
            unsafe { TerminateProcess(process.raw(), 1) };
            return Err(worker_failure(format!(
                "failed to resume the isolated worker: {error}"
            )));
        }
        drop(stdin_reader_guard);
        drop(stdout_writer);
        drop(stderr_writer);
        let stdin = stdin_writer_guard
            .map(|handle| unsafe { std::fs::File::from_raw_handle(handle.into_raw().cast()) });
        Ok(Self {
            pid,
            process,
            thread,
            job,
            null_stdin,
            stdin,
            stdout: Some(unsafe {
                std::fs::File::from_raw_handle(stdout_reader.into_raw().cast())
            }),
            stderr: Some(unsafe {
                std::fs::File::from_raw_handle(stderr_reader.into_raw().cast())
            }),
        })
    }

    fn take_stdin(&mut self) -> Option<std::fs::File> {
        self.stdin.take()
    }

    fn take_stdout(&mut self) -> Option<std::fs::File> {
        self.stdout.take()
    }

    fn take_stderr(&mut self) -> Option<std::fs::File> {
        self.stderr.take()
    }
}

impl IsolatedChild {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn take_stdin(&mut self) -> Option<PipeWriter> {
        self.stdin.take().map(|pipe| Box::new(pipe) as PipeWriter)
    }

    pub fn take_stdout(&mut self) -> Option<PipeReader> {
        self.stdout.take().map(|pipe| Box::new(pipe) as PipeReader)
    }

    pub fn take_stderr(&mut self) -> Option<PipeReader> {
        self.stderr.take().map(|pipe| Box::new(pipe) as PipeReader)
    }

    pub fn try_wait(&mut self) -> Result<Option<ProcessExit>, DocsightError> {
        self.wait_timeout(std::time::Duration::ZERO)
    }

    pub fn wait_timeout(
        &mut self,
        timeout: std::time::Duration,
    ) -> Result<Option<ProcessExit>, DocsightError> {
        let millis = if timeout.is_zero() {
            0
        } else {
            let raw = timeout.as_millis();
            let rounded = if raw == 0 { 1 } else { raw };
            u32::try_from(rounded)
                .unwrap_or(u32::MAX - 1)
                .min(u32::MAX - 1)
        };
        let status = unsafe { WaitForSingleObject(self.process.raw(), millis) };
        if status == WAIT_TIMEOUT {
            return Ok(None);
        }
        if status != WAIT_OBJECT_0 {
            return Err(worker_failure(format!(
                "failed to wait on isolated worker: {}",
                last_error()
            )));
        }
        let mut code: u32 = 0;
        if unsafe { GetExitCodeProcess(self.process.raw(), &mut code) } == 0 {
            return Err(worker_failure(format!(
                "failed to read the isolated worker exit code: {}",
                last_error()
            )));
        }
        Ok(Some(ProcessExit::Code(i64::from(code))))
    }

    pub fn peak_memory_bytes(&self) -> Result<Option<u64>, DocsightError> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        let mut returned = 0u32;
        let size = u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
            .map_err(|_| sandbox_failure("the job object limit structure is too large"))?;
        if unsafe {
            QueryInformationJobObject(
                self.job.raw(),
                JobObjectExtendedLimitInformation,
                &mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *mut c_void,
                size,
                &mut returned,
            )
        } == 0
        {
            return Err(sandbox_failure(format!(
                "failed to query the isolated worker job memory usage: {}",
                last_error()
            )));
        }
        Ok(u64::try_from(limits.PeakProcessMemoryUsed).ok())
    }

    pub fn live_memory_bytes(&self) -> Result<Option<u64>, DocsightError> {
        Ok(super::pressure::process_handle_rss_bytes(
            self.process.raw(),
        ))
    }

    pub fn terminate(&mut self) -> Result<(), DocsightError> {
        if unsafe { TerminateProcess(self.process.raw(), 1) } == 0 {
            let error = last_error();
            if error.raw_os_error() == Some(i32::from_ne_bytes(ERROR_ACCESS_DENIED.to_ne_bytes()))
                && self
                    .wait_timeout(std::time::Duration::from_secs(2))?
                    .is_some()
            {
                return Ok(());
            }
            return Err(worker_failure(format!(
                "failed to terminate isolated worker: {error}"
            )));
        }
        if unsafe { WaitForSingleObject(self.process.raw(), u32::MAX) } != WAIT_OBJECT_0 {
            return Err(worker_failure(format!(
                "failed to reap isolated worker: {}",
                last_error()
            )));
        }
        Ok(())
    }
    pub fn cleanup(mut self) -> Result<(), DocsightError> {
        self.close_handles();
        self.confinement.revoke_remaining()
    }

    fn close_handles(&mut self) {
        self.stdin.take();
        self.stdout.take();
        self.stderr.take();
        if let Some(handle) = self.null_stdin.as_mut() {
            handle.close();
        }
        self.null_stdin = None;
        self.thread.close();
        self.process.close();
        self.job.close();
    }
}

impl Drop for IsolatedChild {
    fn drop(&mut self) {
        self.close_handles();
        let _ = self.confinement.revoke_remaining();
    }
}

fn create_profile(name: &[u16]) -> Result<PSID, i32> {
    let mut sid: PSID = std::ptr::null_mut();
    let result = unsafe {
        CreateAppContainerProfile(
            name.as_ptr(),
            name.as_ptr(),
            name.as_ptr(),
            std::ptr::null(),
            0,
            &mut sid,
        )
    };
    if result < 0 {
        return Err(result);
    }
    Ok(sid)
}

fn profile_already_exists() -> i32 {
    i32::from_ne_bytes((0x8007_0000u32 | ERROR_ALREADY_EXISTS).to_ne_bytes())
}

struct AppContainer {
    name: Vec<u16>,
    sid: PSID,
}

impl AppContainer {
    fn create() -> Result<Self, DocsightError> {
        let sequence = CONTAINER_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let name = wide(OsStr::new(&format!(
            "{CONTAINER_NAME_PREFIX}.{}.{sequence}",
            std::process::id()
        )));
        match create_profile(&name) {
            Ok(sid) => Ok(Self { name, sid }),
            Err(result) if result == profile_already_exists() => {
                unsafe { DeleteAppContainerProfile(name.as_ptr()) };
                let sid = create_profile(&name).map_err(|result| {
                    sandbox_failure(format!(
                        "failed to replace a stale isolated worker AppContainer profile: error {result:#x}"
                    ))
                })?;
                Ok(Self { name, sid })
            }
            Err(result) => Err(sandbox_failure(format!(
                "failed to create the isolated worker AppContainer profile: error {result:#x}"
            ))),
        }
    }

    fn sid(&self) -> PSID {
        self.sid
    }

    fn release(&mut self) {
        if self.sid.is_null() {
            return;
        }
        unsafe { DeleteAppContainerProfile(self.name.as_ptr()) };
        unsafe { FreeSid(self.sid) };
        self.sid = std::ptr::null_mut();
    }
}

struct OwnedHandle {
    handle: HANDLE,
}

impl OwnedHandle {
    fn new(handle: HANDLE) -> Self {
        Self { handle }
    }

    fn raw(&self) -> HANDLE {
        self.handle
    }

    fn into_raw(mut self) -> HANDLE {
        let handle = self.handle;
        self.handle = std::ptr::null_mut();
        handle
    }

    fn close(&mut self) {
        if self.handle.is_null() || self.handle == INVALID_HANDLE_VALUE {
            return;
        }
        unsafe { CloseHandle(self.handle) };
        self.handle = std::ptr::null_mut();
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        self.close();
    }
}

struct ProcThreadAttributeList {
    buffer: Vec<usize>,
    initialized: bool,
}

impl ProcThreadAttributeList {
    fn with_capacity(attributes: u32) -> Result<Self, DocsightError> {
        let mut size = 0usize;
        unsafe {
            InitializeProcThreadAttributeList(std::ptr::null_mut(), attributes, 0, &mut size)
        };
        if size == 0 {
            return Err(sandbox_failure(format!(
                "failed to size the isolated worker attribute list: {}",
                last_error()
            )));
        }
        let words = size / std::mem::size_of::<usize>() + 1;
        let mut list = Self {
            buffer: vec![0usize; words],
            initialized: false,
        };
        if unsafe { InitializeProcThreadAttributeList(list.raw(), attributes, 0, &mut size) } == 0 {
            return Err(sandbox_failure(format!(
                "failed to initialize the isolated worker attribute list: {}",
                last_error()
            )));
        }
        list.initialized = true;
        Ok(list)
    }

    fn raw(&mut self) -> *mut c_void {
        self.buffer.as_mut_ptr() as *mut c_void
    }

    fn set_security_capabilities(
        &mut self,
        capabilities: &mut SECURITY_CAPABILITIES,
    ) -> Result<(), DocsightError> {
        let size = std::mem::size_of::<SECURITY_CAPABILITIES>();
        if unsafe {
            UpdateProcThreadAttribute(
                self.raw(),
                0,
                usize::try_from(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES).unwrap_or_default(),
                capabilities as *mut SECURITY_CAPABILITIES as *const c_void,
                size,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(sandbox_failure(format!(
                "failed to attach the AppContainer identity to the isolated worker: {}",
                last_error()
            )));
        }
        Ok(())
    }

    fn set_handle_list(&mut self, handles: &mut [HANDLE]) -> Result<(), DocsightError> {
        let size = std::mem::size_of_val(handles);
        if unsafe {
            UpdateProcThreadAttribute(
                self.raw(),
                0,
                usize::try_from(PROC_THREAD_ATTRIBUTE_HANDLE_LIST).unwrap_or_default(),
                handles.as_mut_ptr().cast(),
                size,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(sandbox_failure(format!(
                "failed to restrict inherited handles for the isolated worker: {}",
                last_error()
            )));
        }
        Ok(())
    }
}

impl Drop for ProcThreadAttributeList {
    fn drop(&mut self) {
        if !self.initialized {
            return;
        }
        let list = self.raw();
        unsafe { DeleteProcThreadAttributeList(list) };
    }
}

fn create_job(policy: &SandboxPolicy) -> Result<OwnedHandle, DocsightError> {
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(sandbox_failure(format!(
            "failed to create the isolated worker job object: {}",
            last_error()
        )));
    }
    let job = OwnedHandle::new(job);
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    let mut flags = REQUIRED_JOB_LIMITS | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    if let Some(secs) = policy.cpu_timeout_secs {
        flags |= JOB_OBJECT_LIMIT_PROCESS_TIME;
        limits.BasicLimitInformation.PerProcessUserTimeLimit =
            i64::try_from(secs.saturating_mul(HUNDRED_NANOSECONDS_PER_SECOND)).map_err(|_| {
                sandbox_failure("the sandbox CPU timeout exceeds the platform range")
            })?;
    }
    if let Some(mem_bytes) = policy.max_memory_bytes {
        flags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        limits.ProcessMemoryLimit = usize::try_from(mem_bytes)
            .map_err(|_| sandbox_failure("the sandbox memory limit exceeds the platform range"))?;
    }
    limits.BasicLimitInformation.LimitFlags = flags;
    let size = u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
        .map_err(|_| sandbox_failure("the job object limit structure is too large"))?;
    if unsafe {
        SetInformationJobObject(
            job.raw(),
            JobObjectExtendedLimitInformation,
            &limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const c_void,
            size,
        )
    } == 0
    {
        return Err(sandbox_failure(format!(
            "failed to apply memory and CPU limits to the isolated worker job object: {}",
            last_error()
        )));
    }
    Ok(job)
}

fn create_pipe() -> Result<(OwnedHandle, OwnedHandle), DocsightError> {
    let attributes = inheritable_attributes();
    let mut reader: HANDLE = std::ptr::null_mut();
    let mut writer: HANDLE = std::ptr::null_mut();
    if unsafe { CreatePipe(&mut reader, &mut writer, &attributes, 0) } == 0 {
        return Err(worker_failure(format!(
            "failed to create an isolated worker output pipe: {}",
            last_error()
        )));
    }
    let reader = OwnedHandle::new(reader);
    let writer = OwnedHandle::new(writer);
    if unsafe { SetHandleInformation(reader.raw(), HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(worker_failure(format!(
            "failed to restrict inheritance of an isolated worker pipe: {}",
            last_error()
        )));
    }
    Ok((reader, writer))
}

fn create_pipe_for_child_stdin() -> Result<(OwnedHandle, OwnedHandle), DocsightError> {
    let attributes = inheritable_attributes();
    let mut reader: HANDLE = std::ptr::null_mut();
    let mut writer: HANDLE = std::ptr::null_mut();
    if unsafe { CreatePipe(&mut reader, &mut writer, &attributes, 0) } == 0 {
        return Err(worker_failure(format!(
            "failed to create an isolated worker input pipe: {}",
            last_error()
        )));
    }
    let reader = OwnedHandle::new(reader);
    let writer = OwnedHandle::new(writer);
    if unsafe { SetHandleInformation(writer.raw(), HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(worker_failure(format!(
            "failed to restrict inheritance of an isolated worker input pipe: {}",
            last_error()
        )));
    }
    Ok((reader, writer))
}

fn open_null_device() -> Result<OwnedHandle, DocsightError> {
    let attributes = inheritable_attributes();
    let path = wide(OsStr::new("NUL"));
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            FILE_GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &attributes,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(worker_failure(format!(
            "failed to open the null device for the isolated worker: {}",
            last_error()
        )));
    }
    Ok(OwnedHandle::new(handle))
}

fn inheritable_attributes() -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or_default(),
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    }
}

fn set_path_access(
    path: &Path,
    sid: PSID,
    access: u32,
    inheritance: u32,
    mode: ACCESS_MODE,
) -> Result<(), DocsightError> {
    set_path_access_raw(path, sid, access, inheritance, mode).map_err(|(_, error)| error)
}

fn set_path_access_raw(
    path: &Path,
    sid: PSID,
    access: u32,
    inheritance: u32,
    mode: ACCESS_MODE,
) -> Result<(), (u32, DocsightError)> {
    let _serialized = AccessControlLock::acquire().map_err(|error| (0, error))?;
    let wide_path = wide(path.as_os_str());
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err((
            status,
            sandbox_failure(format!(
                "failed to read the access control list of {}: error {status}",
                path.display()
            )),
        ));
    }
    let descriptor = LocalAllocation::new(descriptor);
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: access,
        grfAccessMode: mode,
        grfInheritance: inheritance,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: sid.cast(),
        },
    };
    let mut updated: *mut ACL = std::ptr::null_mut();
    let status = unsafe { SetEntriesInAclW(1, &entry, dacl, &mut updated) };
    if status != 0 {
        return Err((
            status,
            sandbox_failure(format!(
                "failed to build the sandbox access control list for {}: error {status}",
                path.display()
            )),
        ));
    }
    let updated = LocalAllocation::new(updated.cast());
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide_path.as_ptr() as *mut u16,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            updated.raw().cast(),
            std::ptr::null_mut(),
        )
    };
    drop(descriptor);
    if status != 0 {
        return Err((
            status,
            sandbox_failure(format!(
                "failed to update the sandbox access control list for {}: error {status}",
                path.display()
            )),
        ));
    }
    Ok(())
}

fn has_any_package_access(path: &Path, required: u32) -> Result<bool, DocsightError> {
    let _serialized = AccessControlLock::acquire()?;
    let wide_path = wide(path.as_os_str());
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(sandbox_failure(format!(
            "failed to inspect the access control list of {}: error {status}",
            path.display()
        )));
    }
    let _descriptor = LocalAllocation::new(descriptor);
    if dacl.is_null() {
        return Ok(false);
    }
    let mut any_package = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut any_package_len = SECURITY_MAX_SID_SIZE;
    if unsafe {
        CreateWellKnownSid(
            WinBuiltinAnyPackageSid,
            std::ptr::null_mut(),
            any_package.as_mut_ptr().cast(),
            &mut any_package_len,
        )
    } == 0
    {
        return Err(sandbox_failure(format!(
            "failed to construct the ALL APPLICATION PACKAGES SID: {}",
            last_error()
        )));
    }
    let mut world = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut world_len = SECURITY_MAX_SID_SIZE;
    if unsafe {
        CreateWellKnownSid(
            WinWorldSid,
            std::ptr::null_mut(),
            world.as_mut_ptr().cast(),
            &mut world_len,
        )
    } == 0
    {
        return Err(sandbox_failure(format!(
            "failed to construct the Everyone SID: {}",
            last_error()
        )));
    }
    dacl_grants_sid_access(
        dacl,
        any_package.as_mut_ptr().cast(),
        world.as_mut_ptr().cast(),
        required,
    )
}

fn dacl_grants_sid_access(
    dacl: *const ACL,
    any_package_sid: PSID,
    world_sid: PSID,
    required: u32,
) -> Result<bool, DocsightError> {
    let mut info = ACL_SIZE_INFORMATION::default();
    let info_len = u32::try_from(std::mem::size_of::<ACL_SIZE_INFORMATION>())
        .map_err(|_| sandbox_failure("the ACL size information structure is too large"))?;
    if unsafe {
        GetAclInformation(
            dacl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            info_len,
            AclSizeInformation,
        )
    } == 0
    {
        return Err(sandbox_failure(format!(
            "failed to read ACL entry count: {}",
            last_error()
        )));
    }
    let min_ace_size = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
    let mut allowed = 0u32;
    let mut denied = 0u32;
    for index in 0..info.AceCount {
        let mut ace_ptr: *mut c_void = std::ptr::null_mut();
        if unsafe { GetAce(dacl, index, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
            return Err(sandbox_failure(format!(
                "failed to read ACL entry {index}: {}",
                last_error()
            )));
        }
        let header = unsafe { *(ace_ptr.cast::<ACE_HEADER>()) };
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 {
            continue;
        }
        let ace_size = usize::from(header.AceSize);
        let Some(min_sid_header_end) = min_ace_size.checked_add(8) else {
            continue;
        };
        if ace_size < min_sid_header_end {
            continue;
        }
        if header.AceType != ACE_TYPE_ACCESS_ALLOWED && header.AceType != ACE_TYPE_ACCESS_DENIED {
            continue;
        }
        let ace = ace_ptr.cast::<ACCESS_ALLOWED_ACE>();
        let sid_ptr = unsafe { std::ptr::addr_of!((*ace).SidStart) }
            .cast_mut()
            .cast::<c_void>();
        let sub_authority_count = unsafe { *sid_ptr.cast::<u8>().add(1) };
        let Some(sid_len) = usize::from(sub_authority_count)
            .checked_mul(4)
            .and_then(|sub_bytes| 8usize.checked_add(sub_bytes))
        else {
            continue;
        };
        let Some(required_ace_size) = min_ace_size.checked_add(sid_len) else {
            continue;
        };
        if ace_size < required_ace_size || unsafe { IsValidSid(sid_ptr) } == 0 {
            continue;
        }
        let mut mask = unsafe { (*ace).Mask };
        unsafe { MapGenericMask(&mut mask, &FILE_GENERIC_MAPPING) };
        if header.AceType == ACE_TYPE_ACCESS_ALLOWED {
            if unsafe { EqualSid(sid_ptr, any_package_sid) } != 0 {
                allowed |= mask;
            }
        } else if unsafe { EqualSid(sid_ptr, any_package_sid) } != 0
            || unsafe { EqualSid(sid_ptr, world_sid) } != 0
        {
            denied |= mask;
        }
    }
    Ok(((allowed & !denied) & required) == required)
}

struct AccessControlLock {
    handle: OwnedHandle,
}

impl AccessControlLock {
    fn acquire() -> Result<Self, DocsightError> {
        Self::acquire_named(ACCESS_CONTROL_LOCK_NAME)
    }

    fn acquire_named(lock_name: &str) -> Result<Self, DocsightError> {
        let name = wide(OsStr::new(lock_name));
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(sandbox_failure(format!(
                "failed to open the sandbox access control lock: {}",
                last_error()
            )));
        }
        let handle = OwnedHandle::new(handle);
        match unsafe { WaitForSingleObject(handle.raw(), ACCESS_CONTROL_LOCK_TIMEOUT_MS) } {
            WAIT_OBJECT_0 => Ok(Self { handle }),
            WAIT_ABANDONED => {
                unsafe { ReleaseMutex(handle.raw()) };
                Err(sandbox_failure(
                    "the sandbox access control lock was abandoned by a previous process; refusing to modify ACLs over unknown state",
                ))
            }
            WAIT_TIMEOUT => Err(sandbox_failure(
                "timed out waiting for the sandbox access control lock",
            )),
            _ => Err(sandbox_failure(format!(
                "failed to acquire the sandbox access control lock: {}",
                last_error()
            ))),
        }
    }
}

impl Drop for AccessControlLock {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.handle.raw()) };
        self.handle.close();
    }
}

struct LocalAllocation {
    pointer: *mut c_void,
}

impl LocalAllocation {
    fn new(pointer: *mut c_void) -> Self {
        Self { pointer }
    }

    fn raw(&self) -> *mut c_void {
        self.pointer
    }
}

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        if self.pointer.is_null() {
            return;
        }
        unsafe { LocalFree(self.pointer) };
        self.pointer = std::ptr::null_mut();
    }
}

fn writable_directory(path: &Path) -> Result<PathBuf, DocsightError> {
    let canonical = path
        .canonicalize()
        .or_else(|_| path.parent().unwrap_or(Path::new(".")).canonicalize())
        .map_err(|error| {
            sandbox_failure(format!(
                "sandbox write path {} is unavailable: {error}",
                path.display()
            ))
        })?;
    if canonical.is_dir() {
        return Ok(canonical);
    }
    canonical.parent().map(Path::to_path_buf).ok_or_else(|| {
        sandbox_failure(format!(
            "sandbox write path {} has no parent directory",
            path.display()
        ))
    })
}

fn environment_block(overrides: &[(String, String)]) -> Result<Vec<u16>, DocsightError> {
    let mut entries: Vec<(Vec<u16>, usize, &str, &str)> = overrides
        .iter()
        .enumerate()
        .filter(|(_, (key, _))| !key.is_empty())
        .map(|(index, (key, value))| (sort_key(key), index, key.as_str(), value.as_str()))
        .collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

    let mut deduplicated: Vec<(Vec<u16>, &str, &str)> = Vec::with_capacity(entries.len());
    for (upper_key, _, key, value) in entries {
        if let Some(last) = deduplicated.last_mut()
            && last.0 == upper_key
        {
            last.1 = key;
            last.2 = value;
            continue;
        }
        deduplicated.push((upper_key, key, value));
    }

    let mut block = Vec::new();
    for (_, key, value) in deduplicated {
        let mut entry = OsString::from(key);
        entry.push(OsStr::new("="));
        entry.push(OsStr::new(value));
        let encoded = wide(&entry);
        if encoded.iter().rev().skip(1).any(|unit| *unit == 0) {
            return Err(sandbox_failure(
                "an environment variable contains a NUL character",
            ));
        }
        block.extend(encoded);
    }
    block.push(0);
    Ok(block)
}

fn sort_key(value: &str) -> Vec<u16> {
    value.to_uppercase().encode_utf16().collect()
}

fn command_line(binary: &Path, args: &[String]) -> Result<Vec<u16>, DocsightError> {
    let mut line = OsString::new();
    append_argument(&mut line, binary.as_os_str())?;
    for argument in args {
        line.push(OsStr::new(" "));
        append_argument(&mut line, OsStr::new(argument))?;
    }
    let encoded = wide(&line);
    if encoded.iter().rev().skip(1).any(|unit| *unit == 0) {
        return Err(sandbox_failure(
            "an isolated worker argument contains a NUL character",
        ));
    }
    Ok(encoded)
}

fn append_argument(line: &mut OsString, argument: &OsStr) -> Result<(), DocsightError> {
    let text = argument
        .to_str()
        .ok_or_else(|| sandbox_failure("isolated worker arguments must be valid UTF-16 text"))?;
    line.push(OsStr::new("\""));
    let mut backslashes = 0usize;
    for character in text.chars() {
        match character {
            '\\' => {
                backslashes += 1;
                line.push(OsStr::new("\\"));
            }
            '"' => {
                for _ in 0..=backslashes {
                    line.push(OsStr::new("\\"));
                }
                backslashes = 0;
                line.push(OsStr::new("\""));
            }
            _ => {
                backslashes = 0;
                let mut buffer = [0u8; 4];
                line.push(OsStr::new(character.encode_utf8(&mut buffer)));
            }
        }
    }
    for _ in 0..backslashes {
        line.push(OsStr::new("\\"));
    }
    line.push(OsStr::new("\""));
    Ok(())
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

fn last_error() -> std::io::Error {
    std::io::Error::from_raw_os_error(i32::from_ne_bytes(unsafe { GetLastError() }.to_ne_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{ERROR_INVALID_HANDLE, GetHandleInformation};

    #[test]
    fn abandoned_access_control_lock_fails_closed() -> Result<(), Box<dyn std::error::Error>> {
        let lock_name = format!(
            r"Local\DocSight.Sandbox.TestAbandoned.{}.{}",
            std::process::id(),
            CONTAINER_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        let owner_name = wide(OsStr::new(&lock_name));
        let keeper =
            OwnedHandle::new(unsafe { CreateMutexW(std::ptr::null(), 0, owner_name.as_ptr()) });
        assert!(!keeper.raw().is_null());
        let thread_name = lock_name.clone();
        let handle = std::thread::spawn(move || {
            let wide_name = wide(OsStr::new(&thread_name));
            let mutex =
                OwnedHandle::new(unsafe { CreateMutexW(std::ptr::null(), 0, wide_name.as_ptr()) });
            assert!(!mutex.raw().is_null());
            let wait = unsafe { WaitForSingleObject(mutex.raw(), 5_000) };
            assert_eq!(wait, WAIT_OBJECT_0);
        });
        handle.join().map_err(|_| "owner thread panicked")?;

        let result = AccessControlLock::acquire_named(&lock_name);
        assert!(
            result.is_err(),
            "WAIT_ABANDONED must fail closed instead of succeeding"
        );
        Ok(())
    }

    #[test]
    fn handle_inheritance_excludes_extra_parent_handles() -> Result<(), Box<dyn std::error::Error>>
    {
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let dir = tempfile::tempdir()?;
        let probe_file = dir.path().join("secret.txt");
        std::fs::write(&probe_file, b"parent-only")?;
        let attributes = inheritable_attributes();
        let wide_path = wide(probe_file.as_os_str());
        let extra = OwnedHandle::new(unsafe {
            CreateFileW(
                wide_path.as_ptr(),
                FILE_GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                &attributes,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        });
        assert_ne!(extra.raw(), INVALID_HANDLE_VALUE);
        let mut flags = 0u32;
        assert_ne!(unsafe { GetHandleInformation(extra.raw(), &mut flags) }, 0);
        assert_ne!(flags & HANDLE_FLAG_INHERIT, 0);
        let mut parent_info = BY_HANDLE_FILE_INFORMATION::default();
        assert_ne!(
            unsafe { GetFileInformationByHandle(extra.raw(), &mut parent_info) },
            0
        );

        let exe = std::env::current_exe()?;
        let args = vec![
            "--exact".to_owned(),
            "platform::windows::tests::inherited_handle_child".to_owned(),
            "--ignored".to_owned(),
            "--nocapture".to_owned(),
        ];
        let env = vec![
            (
                "DOCSIGHT_PROBE_EXTRA_HANDLE".to_owned(),
                (extra.raw() as usize).to_string(),
            ),
            (
                "DOCSIGHT_PROBE_FILE_ID".to_owned(),
                format!(
                    "{}:{}:{}",
                    parent_info.dwVolumeSerialNumber,
                    parent_info.nFileIndexHigh,
                    parent_info.nFileIndexLow
                ),
            ),
        ];
        let request = SpawnRequest {
            binary: &exe,
            args: &args,
            environment: &env,
            read_paths: &[],
            write_paths: &[],
            temp_dir: None,
            interactive_stdin: false,
        };
        let mut child = spawn_isolated(&request, &SandboxPolicy::default())?;
        let mut stderr_text = String::new();
        if let Some(mut stderr) = child.take_stderr() {
            stderr.read_to_string(&mut stderr_text)?;
        }
        let mut stdout_text = String::new();
        if let Some(mut stdout) = child.take_stdout() {
            stdout.read_to_string(&mut stdout_text)?;
        }
        let exit = loop {
            if let Some(exit) = child.try_wait()? {
                break exit;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        const STATUS_INVALID_HANDLE: i64 = 0xC000_0008;
        let cleanup = child.cleanup();
        cleanup?;
        match exit {
            ProcessExit::Code(0) => Ok(()),
            ProcessExit::Code(STATUS_INVALID_HANDLE)
                if stderr_text.contains("CHECKING_INHERITED_HANDLE") =>
            {
                Ok(())
            }
            ProcessExit::Code(code) => Err(format!(
                "child failed with exit code {code:#x}: stdout={stdout_text:?} stderr={stderr_text:?}"
            )
            .into()),
        }
    }

    #[test]
    fn confinement_revoke_propagates_acl_failure() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let mut confinement = Confinement::new(AppContainer::create()?);
        confinement.granted.push(directory.path().join("missing"));
        let result = confinement.revoke();
        assert!(result.is_err());
        let message = match result {
            Err(error) => error.to_string(),
            Ok(()) => String::new(),
        };
        assert!(message.contains("failed to revoke sandbox access control entries"));
        Ok(())
    }

    #[test]
    fn any_package_access_check_reflects_granted_and_revoked_dacl()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let file = directory.path().join("probe.bin");
        std::fs::write(&file, b"binary")?;
        let mut any_package = [0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut len = SECURITY_MAX_SID_SIZE;
        assert_ne!(
            unsafe {
                CreateWellKnownSid(
                    WinBuiltinAnyPackageSid,
                    std::ptr::null_mut(),
                    any_package.as_mut_ptr().cast(),
                    &mut len,
                )
            },
            0
        );
        let sid = any_package.as_mut_ptr().cast();
        let before = has_any_package_access(&file, BINARY_ACCESS)?;
        set_path_access(&file, sid, BINARY_ACCESS, 0, SET_ACCESS)?;
        let granted = has_any_package_access(&file, BINARY_ACCESS)?;
        set_path_access(&file, sid, 0, 0, REVOKE_ACCESS)?;
        let after = has_any_package_access(&file, BINARY_ACCESS)?;
        assert!(!before);
        assert!(granted);
        assert!(!after);
        Ok(())
    }

    #[test]
    fn environment_block_deduplicates_case_insensitively_keeping_last_and_sorts()
    -> Result<(), Box<dyn std::error::Error>> {
        let overrides = vec![
            ("Path".to_owned(), "first".to_owned()),
            ("beta".to_owned(), "two".to_owned()),
            ("".to_owned(), "skip".to_owned()),
            ("ALPHA".to_owned(), "one".to_owned()),
            ("pAtH".to_owned(), "second".to_owned()),
            ("PATH".to_owned(), "third".to_owned()),
            ("Straße".to_owned(), "old".to_owned()),
            ("STRASSE".to_owned(), "new".to_owned()),
            ("zeta".to_owned(), "last".to_owned()),
        ];
        let block = environment_block(&overrides)?;
        let decoded = decode_environment_block(&block)?;
        assert_eq!(
            decoded,
            vec![
                "ALPHA=one".to_owned(),
                "beta=two".to_owned(),
                "PATH=third".to_owned(),
                "STRASSE=new".to_owned(),
                "zeta=last".to_owned(),
            ]
        );
        let invalid = vec![
            ("BAD".to_owned(), "a\0b".to_owned()),
            ("good".to_owned(), "ok".to_owned()),
        ];
        assert!(environment_block(&invalid).is_err());
        let shadowed = vec![
            ("BAD".to_owned(), "a\0b".to_owned()),
            ("bad".to_owned(), "clean".to_owned()),
        ];
        assert_eq!(
            decode_environment_block(&environment_block(&shadowed)?)?,
            vec!["bad=clean".to_owned()]
        );
        Ok(())
    }

    #[test]
    fn environment_block_scales_cleanly_on_many_entries() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut overrides = Vec::with_capacity(2_000);
        for index in 0..1_000 {
            overrides.push((format!("var_{index:04}"), format!("old_{index}")));
        }
        for index in (0..1_000).rev() {
            overrides.push((format!("VAR_{index:04}"), format!("new_{index}")));
        }
        let decoded = decode_environment_block(&environment_block(&overrides)?)?;
        assert_eq!(decoded.len(), 1_000);
        assert_eq!(decoded[0], "VAR_0000=new_0");
        assert_eq!(decoded[999], "VAR_0999=new_999");
        Ok(())
    }

    fn decode_environment_block(block: &[u16]) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        assert!(block.ends_with(&[0]));
        let mut entries = Vec::new();
        let mut start = 0usize;
        while start < block.len() && block[start] != 0 {
            let end = block[start..]
                .iter()
                .position(|unit| *unit == 0)
                .ok_or("missing entry terminator")?
                + start;
            entries.push(
                OsString::from_wide(&block[start..end])
                    .to_string_lossy()
                    .into_owned(),
            );
            start = end + 1;
        }
        Ok(entries)
    }

    #[test]
    #[ignore = "Invoked as a subprocess fixture by handle_inheritance_excludes_extra_parent_handles"]
    fn inherited_handle_child() -> Result<(), Box<dyn std::error::Error>> {
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_TYPE_DISK, GetFileInformationByHandle, GetFileType,
        };
        let raw = std::env::var("DOCSIGHT_PROBE_EXTRA_HANDLE")?.parse::<usize>()?;
        let expected_id = std::env::var("DOCSIGHT_PROBE_FILE_ID")?;
        std::io::Write::write_all(&mut std::io::stderr(), b"CHECKING_INHERITED_HANDLE\n")?;
        let handle = raw as HANDLE;
        let mut flags = 0u32;
        if unsafe { GetHandleInformation(handle, &mut flags) } == 0 {
            assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_HANDLE);
            return Ok(());
        }
        let file_type = unsafe { GetFileType(handle) };
        if file_type != FILE_TYPE_DISK {
            return Ok(());
        }
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
            return Ok(());
        }
        let actual_id = format!(
            "{}:{}:{}",
            info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow
        );
        assert_ne!(
            actual_id, expected_id,
            "extra parent file handle {raw:#x} was inherited into AppContainer child"
        );
        Ok(())
    }
}
