#![allow(unsafe_code)]

use crate::SandboxProbeReport;
use docsight_core::{DiskSpaceSnapshot, PressureProbe, SystemMemorySnapshot};
use std::path::Path;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ActiveOsLimits {
    pub address_space_bytes: Option<u64>,
    pub cpu_time_secs: Option<u64>,
    pub open_files_limit: Option<u64>,
    pub cgroup_memory_max_bytes: Option<u64>,
    pub cgroup_cpu_quota_us: Option<u64>,
    pub cgroup_cpu_period_us: Option<u64>,
    pub windows_in_job: Option<bool>,
    pub windows_job_memory_limit_bytes: Option<u64>,
    pub windows_app_container: Option<bool>,
}

pub fn probe_active_os_limits() -> ActiveOsLimits {
    os_active_limits()
}

pub fn probe_sandbox_readiness(in_sandbox_worker: bool) -> SandboxProbeReport {
    if in_sandbox_worker {
        return SandboxProbeReport {
            available: true,
            active: true,
            detail: "active_sandbox_worker".to_owned(),
        };
    }
    os_sandbox_readiness()
}

pub struct OsPressureProbe;

impl OsPressureProbe {
    pub fn new() -> Self {
        Self
    }
}

impl Default for OsPressureProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl PressureProbe for OsPressureProbe {
    fn memory_snapshot(&self) -> Option<SystemMemorySnapshot> {
        os_memory_snapshot()
    }

    fn disk_snapshot(&self, path: &Path) -> Option<DiskSpaceSnapshot> {
        os_disk_snapshot(path)
    }
}

pub fn process_rss_bytes(pid: u32) -> Option<u64> {
    os_process_rss_bytes(pid)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_meminfo(contents: &str) -> Option<(u64, u64)> {
    let mut total_bytes = None;
    let mut available_bytes = None;
    for line in contents.lines() {
        let mut parts = line.split_whitespace();
        let Some(label) = parts.next() else {
            continue;
        };
        let Some(raw_value) = parts.next() else {
            continue;
        };
        let Ok(value) = raw_value.parse::<u64>() else {
            continue;
        };
        let unit = parts.next().unwrap_or("kB");
        let bytes = if unit.eq_ignore_ascii_case("kB") {
            value.checked_mul(1024)?
        } else {
            value
        };
        if label == "MemTotal:" {
            total_bytes = Some(bytes);
        } else if label == "MemAvailable:" {
            available_bytes = Some(bytes);
        }
        if let (Some(total), Some(available)) = (total_bytes, available_bytes) {
            return Some((total, available));
        }
    }
    match (total_bytes, available_bytes) {
        (Some(total), Some(available)) => Some((total, available)),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_statm_rss_bytes(contents: &str, page_size: u64) -> Option<u64> {
    if page_size == 0 {
        return None;
    }
    let resident_pages = contents.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    resident_pages.checked_mul(page_size)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_cgroup_v2_memory_value(contents: &str) -> Option<u64> {
    let trimmed = contents.trim();
    if trimmed.is_empty() || trimmed == "max" {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_cgroup_v2_cpu_max(contents: &str) -> Option<(u64, u64)> {
    let mut parts = contents.split_whitespace();
    let quota_raw = parts.next()?;
    let period_raw = parts.next()?;
    if quota_raw == "max" {
        return None;
    }
    let quota = quota_raw.parse::<u64>().ok().filter(|v| *v > 0)?;
    let period = period_raw.parse::<u64>().ok().filter(|v| *v > 0)?;
    Some((quota, period))
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn read_cgroup_v2_cpu_at(root: &Path, relative: &str) -> Option<(u64, u64)> {
    let start = if relative.is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    let mut tightest: Option<(u64, u64)> = None;
    let mut cursor = start.as_path();
    loop {
        if let Some((quota, period)) = std::fs::read_to_string(cursor.join("cpu.max"))
            .ok()
            .and_then(|text| parse_cgroup_v2_cpu_max(&text))
        {
            let replace = match tightest {
                None => true,
                Some((best_quota, best_period)) => {
                    let lhs = u128::from(quota).saturating_mul(u128::from(best_period));
                    let rhs = u128::from(best_quota).saturating_mul(u128::from(period));
                    lhs < rhs || (lhs == rhs && quota < best_quota)
                }
            };
            if replace {
                tightest = Some((quota, period));
            }
        }
        if cursor == root {
            break;
        }
        let Some(parent) = cursor.parent() else {
            break;
        };
        if !parent.starts_with(root) {
            break;
        }
        cursor = parent;
    }
    tightest
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_psi_some_avg10_millipct(contents: &str) -> Option<u32> {
    for line in contents.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() != Some("some") {
            continue;
        }
        for field in parts {
            let Some(raw) = field.strip_prefix("avg10=") else {
                continue;
            };
            return parse_percent_to_millipct(raw);
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_percent_to_millipct(raw: &str) -> Option<u32> {
    let (whole_str, frac_str) = match raw.split_once('.') {
        Some((whole, frac)) => (whole, frac),
        None => (raw, ""),
    };
    let whole = whole_str.parse::<u32>().ok()?;
    let mut frac_millis = 0_u32;
    let mut scale = 100_u32;
    for byte in frac_str.bytes().take(3) {
        if !byte.is_ascii_digit() {
            return None;
        }
        frac_millis = frac_millis.checked_add(u32::from(byte - b'0').checked_mul(scale)?)?;
        scale /= 10;
    }
    whole.checked_mul(1_000)?.checked_add(frac_millis)
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn nearest_existing_path(path: &Path) -> Option<std::path::PathBuf> {
    let resolved = if path.is_relative() {
        std::env::current_dir().ok()?.join(path)
    } else {
        path.to_path_buf()
    };
    for ancestor in resolved.ancestors() {
        if !ancestor.as_os_str().is_empty() && ancestor.exists() {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

#[cfg(target_os = "windows")]
pub(crate) fn process_handle_rss_bytes(
    handle: windows_sys::Win32::Foundation::HANDLE,
) -> Option<u64> {
    let counters = query_process_memory_counters(handle)?;
    u64::try_from(counters.WorkingSetSize).ok()
}

#[cfg(target_os = "windows")]
fn query_process_memory_counters(
    handle: windows_sys::Win32::Foundation::HANDLE,
) -> Option<windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS_EX> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    let size = u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>()).ok()?;
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size,
        ..Default::default()
    };
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            handle,
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            size,
        )
    };
    if ok == 0 {
        return None;
    }
    Some(counters)
}

#[cfg(target_os = "windows")]
fn query_active_job_memory_limit(
    private_usage: Option<u64>,
    working_set: Option<u64>,
) -> (Option<u64>, Option<u64>) {
    use std::ffi::c_void;
    use windows_sys::Win32::System::JobObjects::{
        IsProcessInJob, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        QueryInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut in_job = 0;
    if unsafe { IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) } == 0
        || in_job == 0
    {
        return (None, None);
    }
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    let mut returned = 0_u32;
    let Ok(size) = u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
    else {
        return (None, None);
    };
    if unsafe {
        QueryInformationJobObject(
            std::ptr::null_mut(),
            JobObjectExtendedLimitInformation,
            (&mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
            size,
            &mut returned,
        )
    } == 0
    {
        return (None, None);
    }
    let flags = limits.BasicLimitInformation.LimitFlags;
    let process_limit = if flags & JOB_OBJECT_LIMIT_PROCESS_MEMORY != 0 {
        u64::try_from(limits.ProcessMemoryLimit)
            .ok()
            .filter(|limit| *limit > 0)
    } else {
        None
    };
    let job_limit = if flags & JOB_OBJECT_LIMIT_JOB_MEMORY != 0 {
        u64::try_from(limits.JobMemoryLimit)
            .ok()
            .filter(|limit| *limit > 0)
    } else {
        None
    };
    let job_usage_lower_bound = private_usage.or(working_set);
    match (process_limit, job_limit) {
        (Some(proc_lim), Some(job_lim)) if proc_lim <= job_lim => (Some(proc_lim), private_usage),
        (Some(_), Some(job_lim)) => (Some(job_lim), job_usage_lower_bound),
        (Some(proc_lim), None) => (Some(proc_lim), private_usage),
        (None, Some(job_lim)) => (Some(job_lim), job_usage_lower_bound),
        (None, None) => (None, None),
    }
}

#[cfg(target_os = "windows")]
fn os_memory_snapshot() -> Option<SystemMemorySnapshot> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut status = MEMORYSTATUSEX {
        dwLength: u32::try_from(std::mem::size_of::<MEMORYSTATUSEX>()).ok()?,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return None;
    }
    let counters = query_process_memory_counters(unsafe { GetCurrentProcess() });
    let process_rss_bytes = counters
        .as_ref()
        .and_then(|item| u64::try_from(item.WorkingSetSize).ok());
    let private_usage = counters
        .as_ref()
        .and_then(|item| u64::try_from(item.PrivateUsage).ok());
    let (cgroup_limit_bytes, cgroup_current_bytes) =
        query_active_job_memory_limit(private_usage, process_rss_bytes);
    Some(SystemMemorySnapshot {
        total_bytes: status.ullTotalPhys,
        available_bytes: status.ullAvailPhys,
        process_rss_bytes,
        cgroup_limit_bytes,
        cgroup_current_bytes,
        psi_some_avg10_millipct: None,
    })
}

#[cfg(target_os = "windows")]
fn os_process_rss_bytes(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if pid == std::process::id() {
        return process_handle_rss_bytes(unsafe { GetCurrentProcess() });
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let rss = process_handle_rss_bytes(handle);
    unsafe { CloseHandle(handle) };
    rss
}

#[cfg(target_os = "windows")]
fn os_disk_snapshot(path: &Path) -> Option<DiskSpaceSnapshot> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let target = nearest_existing_path(path)?;
    let wide: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut available_bytes = 0_u64;
    let mut total_bytes = 0_u64;
    let mut free_bytes = 0_u64;
    if unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available_bytes,
            &mut total_bytes,
            &mut free_bytes,
        )
    } == 0
    {
        return None;
    }
    Some(DiskSpaceSnapshot {
        available_bytes,
        total_bytes,
    })
}

#[cfg(target_os = "windows")]
fn query_windows_app_container() -> Option<bool> {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TokenIsAppContainer};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let size = u32::try_from(std::mem::size_of::<u32>()).ok()?;
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let mut is_app_container: u32 = 0;
    let mut returned: u32 = 0;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenIsAppContainer,
            (&mut is_app_container as *mut u32).cast::<c_void>(),
            size,
            &mut returned,
        )
    };
    unsafe { CloseHandle(token) };
    if ok == 0 || returned != size {
        return None;
    }
    Some(is_app_container != 0)
}

#[cfg(target_os = "windows")]
fn os_active_limits() -> ActiveOsLimits {
    use std::ffi::c_void;
    use windows_sys::Win32::System::JobObjects::{
        IsProcessInJob, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
        JOB_OBJECT_LIMIT_PROCESS_TIME, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, QueryInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut out = ActiveOsLimits {
        windows_app_container: query_windows_app_container(),
        ..ActiveOsLimits::default()
    };
    let mut in_job = 0;
    if unsafe { IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) } == 0 {
        return out;
    }
    out.windows_in_job = Some(in_job != 0);
    if in_job == 0 {
        return out;
    }
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    let mut returned = 0_u32;
    let Ok(size) = u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
    else {
        return out;
    };
    if unsafe {
        QueryInformationJobObject(
            std::ptr::null_mut(),
            JobObjectExtendedLimitInformation,
            (&mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
            size,
            &mut returned,
        )
    } == 0
    {
        return out;
    }
    let flags = limits.BasicLimitInformation.LimitFlags;
    let process_mem = if flags & JOB_OBJECT_LIMIT_PROCESS_MEMORY != 0 {
        u64::try_from(limits.ProcessMemoryLimit)
            .ok()
            .filter(|v| *v > 0)
    } else {
        None
    };
    let job_mem = if flags & JOB_OBJECT_LIMIT_JOB_MEMORY != 0 {
        u64::try_from(limits.JobMemoryLimit).ok().filter(|v| *v > 0)
    } else {
        None
    };
    out.windows_job_memory_limit_bytes = match (process_mem, job_mem) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    if flags & JOB_OBJECT_LIMIT_PROCESS_TIME != 0
        && let Ok(ticks) = u64::try_from(limits.BasicLimitInformation.PerProcessUserTimeLimit)
        && ticks > 0
    {
        out.cpu_time_secs = Some(ticks.div_ceil(10_000_000));
    }
    out
}

#[cfg(target_os = "windows")]
fn os_sandbox_readiness() -> SandboxProbeReport {
    let app_container = query_windows_app_container().unwrap_or(false);
    SandboxProbeReport {
        available: true,
        active: app_container,
        detail: "appcontainer+job_object_available".to_owned(),
    }
}

#[cfg(target_os = "linux")]
fn os_memory_snapshot() -> Option<SystemMemorySnapshot> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let (total_bytes, available_bytes) = parse_proc_meminfo(&meminfo)?;
    let process_rss_bytes = read_linux_statm_rss(Path::new("/proc/self/statm"));
    let (cgroup_limit_bytes, cgroup_current_bytes) = read_cgroup_v2_memory();
    let psi_some_avg10_millipct = std::fs::read_to_string("/proc/pressure/memory")
        .ok()
        .and_then(|text| parse_psi_some_avg10_millipct(&text));
    Some(SystemMemorySnapshot {
        total_bytes,
        available_bytes,
        process_rss_bytes,
        cgroup_limit_bytes,
        cgroup_current_bytes,
        psi_some_avg10_millipct,
    })
}

#[cfg(target_os = "linux")]
fn os_process_rss_bytes(pid: u32) -> Option<u64> {
    let path = std::path::PathBuf::from(format!("/proc/{pid}/statm"));
    read_linux_statm_rss(&path)
}

#[cfg(target_os = "linux")]
fn read_linux_statm_rss(path: &Path) -> Option<u64> {
    let raw_page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = u64::try_from(raw_page_size).ok().filter(|size| *size > 0)?;
    let contents = std::fs::read_to_string(path).ok()?;
    parse_proc_statm_rss_bytes(&contents, page_size)
}

#[cfg(target_os = "linux")]
fn read_cgroup_v2_memory() -> (Option<u64>, Option<u64>) {
    let Ok(proc_cgroup) = std::fs::read_to_string("/proc/self/cgroup") else {
        return (None, None);
    };
    let Some(relative) = crate::parse_cgroup_v2_path(&proc_cgroup) else {
        return (None, None);
    };
    read_cgroup_v2_memory_at(Path::new("/sys/fs/cgroup"), relative)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn read_cgroup_v2_memory_at(root: &Path, relative: &str) -> (Option<u64>, Option<u64>) {
    let start = if relative.is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    let mut base_current = None;
    let mut tightest: Option<(u64, Option<u64>)> = None;
    let mut cursor = start.as_path();
    loop {
        let current = std::fs::read_to_string(cursor.join("memory.current"))
            .ok()
            .and_then(|text| parse_cgroup_v2_memory_value(&text));
        if cursor == start.as_path() {
            base_current = current;
        }
        let max_limit = std::fs::read_to_string(cursor.join("memory.max"))
            .ok()
            .and_then(|text| parse_cgroup_v2_memory_value(&text));
        let high_limit = std::fs::read_to_string(cursor.join("memory.high"))
            .ok()
            .and_then(|text| parse_cgroup_v2_memory_value(&text));
        let level_limit = match (max_limit, high_limit) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(limit) = level_limit {
            let should_replace = match tightest {
                None => true,
                Some((best_limit, best_current)) => {
                    let candidate_headroom = current
                        .map(|cur| limit.saturating_sub(cur))
                        .unwrap_or(limit);
                    let best_headroom = best_current
                        .map(|cur| best_limit.saturating_sub(cur))
                        .unwrap_or(best_limit);
                    candidate_headroom < best_headroom
                        || (candidate_headroom == best_headroom && limit < best_limit)
                }
            };
            if should_replace {
                tightest = Some((limit, current));
            }
        }
        if cursor == root {
            break;
        }
        let Some(parent) = cursor.parent() else {
            break;
        };
        if !parent.starts_with(root) {
            break;
        }
        cursor = parent;
    }
    match tightest {
        Some((limit, current)) => (Some(limit), current.or(base_current)),
        None => (None, base_current),
    }
}

#[cfg(target_os = "macos")]
fn os_memory_snapshot() -> Option<SystemMemorySnapshot> {
    let total_bytes = macos_hw_memsize()?;
    let available_bytes = macos_available_bytes().unwrap_or(0).min(total_bytes);
    let process_rss_bytes = super::macos::physical_footprint_for_pid(std::process::id()).ok();
    Some(SystemMemorySnapshot {
        total_bytes,
        available_bytes,
        process_rss_bytes,
        cgroup_limit_bytes: None,
        cgroup_current_bytes: None,
        psi_some_avg10_millipct: None,
    })
}

#[cfg(target_os = "macos")]
fn os_process_rss_bytes(pid: u32) -> Option<u64> {
    super::macos::physical_footprint_for_pid(pid).ok()
}

#[cfg(target_os = "macos")]
fn macos_hw_memsize() -> Option<u64> {
    let name = std::ffi::CString::new("hw.memsize").ok()?;
    let mut memsize: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut memsize as *mut u64).cast::<libc::c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || size != std::mem::size_of::<u64>() {
        return None;
    }
    Some(memsize)
}

#[cfg(target_os = "macos")]
fn macos_available_bytes() -> Option<u64> {
    unsafe extern "C" {
        static mach_task_self_: libc::mach_port_t;
        fn mach_host_self() -> libc::mach_port_t;
        fn mach_port_deallocate(
            task: libc::mach_port_t,
            name: libc::mach_port_t,
        ) -> libc::kern_return_t;
    }

    let raw_page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = u64::try_from(raw_page_size).ok().filter(|size| *size > 0)?;
    let host = unsafe { mach_host_self() };
    let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let status = unsafe {
        libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&mut stats as *mut libc::vm_statistics64).cast::<libc::integer_t>(),
            &mut count,
        )
    };
    unsafe {
        let _ = mach_port_deallocate(mach_task_self_, host);
    }
    if status != libc::KERN_SUCCESS {
        return None;
    }
    let avail_pages = u64::from(stats.free_count).checked_add(u64::from(stats.inactive_count))?;
    avail_pages.checked_mul(page_size)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(clippy::useless_conversion)]
fn os_disk_snapshot(path: &Path) -> Option<DiskSpaceSnapshot> {
    use std::os::unix::ffi::OsStrExt;

    let target = nearest_existing_path(path)?;
    let c_path = std::ffi::CString::new(target.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let block_size = u64::from(stat.f_frsize);
    if block_size == 0 {
        return None;
    }
    let available_bytes = u64::from(stat.f_bavail).checked_mul(block_size)?;
    let total_bytes = u64::from(stat.f_blocks).checked_mul(block_size)?;
    Some(DiskSpaceSnapshot {
        available_bytes,
        total_bytes,
    })
}

#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "uclibc")))]
type RlimitResource = libc::__rlimit_resource_t;

#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        not(any(target_env = "gnu", target_env = "uclibc"))
    )
))]
type RlimitResource = libc::c_int;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(clippy::useless_conversion)]
fn read_soft_rlimit(resource: RlimitResource) -> Option<u64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(resource, &mut limit) } != 0 {
        return None;
    }
    if limit.rlim_cur == libc::RLIM_INFINITY {
        return None;
    }
    Some(u64::from(limit.rlim_cur))
}

#[cfg(target_os = "linux")]
fn os_active_limits() -> ActiveOsLimits {
    let (cgroup_memory_max_bytes, _) = read_cgroup_v2_memory();
    let (cgroup_cpu_quota_us, cgroup_cpu_period_us) = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .as_deref()
        .and_then(crate::parse_cgroup_v2_path)
        .and_then(|relative| read_cgroup_v2_cpu_at(Path::new("/sys/fs/cgroup"), relative))
        .map_or((None, None), |(q, p)| (Some(q), Some(p)));
    ActiveOsLimits {
        address_space_bytes: read_soft_rlimit(libc::RLIMIT_AS),
        cpu_time_secs: read_soft_rlimit(libc::RLIMIT_CPU),
        open_files_limit: read_soft_rlimit(libc::RLIMIT_NOFILE),
        cgroup_memory_max_bytes,
        cgroup_cpu_quota_us,
        cgroup_cpu_period_us,
        windows_in_job: None,
        windows_job_memory_limit_bytes: None,
        windows_app_container: None,
    }
}

#[cfg(target_os = "linux")]
fn os_sandbox_readiness() -> SandboxProbeReport {
    const LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    let landlock_abi = unsafe {
        libc::syscall(
            LANDLOCK_CREATE_RULESET,
            std::ptr::null::<libc::c_void>(),
            0_usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    let seccomp = unsafe { libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) };
    match (landlock_abi >= 1, seccomp >= 0) {
        (true, true) => SandboxProbeReport {
            available: true,
            active: seccomp == 2,
            detail: format!("landlock_v{landlock_abi}+seccomp"),
        },
        (false, true) => SandboxProbeReport {
            available: false,
            active: false,
            detail: "landlock_unavailable".to_owned(),
        },
        (true, false) => SandboxProbeReport {
            available: false,
            active: false,
            detail: "seccomp_unavailable".to_owned(),
        },
        (false, false) => SandboxProbeReport {
            available: false,
            active: false,
            detail: "landlock_and_seccomp_unavailable".to_owned(),
        },
    }
}

#[cfg(target_os = "macos")]
fn os_active_limits() -> ActiveOsLimits {
    ActiveOsLimits {
        address_space_bytes: read_soft_rlimit(libc::RLIMIT_AS),
        cpu_time_secs: read_soft_rlimit(libc::RLIMIT_CPU),
        open_files_limit: read_soft_rlimit(libc::RLIMIT_NOFILE),
        cgroup_memory_max_bytes: None,
        cgroup_cpu_quota_us: None,
        cgroup_cpu_period_us: None,
        windows_in_job: None,
        windows_job_memory_limit_bytes: None,
        windows_app_container: None,
    }
}

#[cfg(target_os = "macos")]
fn os_sandbox_readiness() -> SandboxProbeReport {
    SandboxProbeReport {
        available: true,
        active: false,
        detail: "seatbelt_available".to_owned(),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn os_active_limits() -> ActiveOsLimits {
    ActiveOsLimits::default()
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn os_sandbox_readiness() -> SandboxProbeReport {
    SandboxProbeReport {
        available: false,
        active: false,
        detail: "unsupported_platform".to_owned(),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn os_memory_snapshot() -> Option<SystemMemorySnapshot> {
    None
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn os_process_rss_bytes(_pid: u32) -> Option<u64> {
    None
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn os_disk_snapshot(_path: &Path) -> Option<DiskSpaceSnapshot> {
    None
}

#[cfg(test)]
mod tests {
    use super::{
        OsPressureProbe, parse_cgroup_v2_cpu_max, parse_cgroup_v2_memory_value, parse_proc_meminfo,
        parse_proc_statm_rss_bytes, parse_psi_some_avg10_millipct, probe_active_os_limits,
        probe_sandbox_readiness, process_rss_bytes, read_cgroup_v2_cpu_at,
        read_cgroup_v2_memory_at,
    };
    use docsight_core::PressureProbe;

    #[test]
    fn parses_and_resolves_nested_cgroup_v2_cpu_quotas() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(parse_cgroup_v2_cpu_max("max 100000\n"), None);
        assert_eq!(
            parse_cgroup_v2_cpu_max("50000 100000\n"),
            Some((50_000, 100_000))
        );
        assert_eq!(parse_cgroup_v2_cpu_max("0 100000\n"), None);
        assert_eq!(parse_cgroup_v2_cpu_max("50000 0\n"), None);
        assert_eq!(parse_cgroup_v2_cpu_max(""), None);

        let root = tempfile::tempdir()?;
        let parent = root.path().join("slice");
        let child = parent.join("container");
        std::fs::create_dir_all(&child)?;
        std::fs::write(parent.join("cpu.max"), "200000 100000\n")?;
        std::fs::write(child.join("cpu.max"), "max 100000\n")?;
        assert_eq!(
            read_cgroup_v2_cpu_at(root.path(), "slice/container"),
            Some((200_000, 100_000))
        );

        std::fs::write(child.join("cpu.max"), "50000 100000\n")?;
        assert_eq!(
            read_cgroup_v2_cpu_at(root.path(), "slice/container"),
            Some((50_000, 100_000))
        );

        std::fs::write(parent.join("cpu.max"), "25000 100000\n")?;
        assert_eq!(
            read_cgroup_v2_cpu_at(root.path(), "slice/container"),
            Some((25_000, 100_000))
        );
        Ok(())
    }

    #[test]
    fn host_active_limits_and_sandbox_readiness_probes_succeed() {
        let _limits = probe_active_os_limits();
        let active_worker = probe_sandbox_readiness(true);
        assert!(active_worker.available);
        assert!(active_worker.active);
        assert_eq!(active_worker.detail, "active_sandbox_worker");
        let host_probe = probe_sandbox_readiness(false);
        assert!(!host_probe.detail.is_empty());
    }

    #[test]
    fn resolves_cgroup_v2_private_and_nested_ancestor_limits()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("memory.current"), "40000000\n")?;
        std::fs::write(root.path().join("memory.max"), "200000000\n")?;
        std::fs::write(root.path().join("memory.high"), "150000000\n")?;
        assert_eq!(
            read_cgroup_v2_memory_at(root.path(), ""),
            (Some(150_000_000), Some(40_000_000))
        );

        let nested_root = tempfile::tempdir()?;
        let parent = nested_root.path().join("slice");
        let child = parent.join("container");
        std::fs::create_dir_all(&child)?;
        std::fs::write(parent.join("memory.max"), "201326592\n")?;
        std::fs::write(parent.join("memory.high"), "max\n")?;
        std::fs::write(parent.join("memory.current"), "120000000\n")?;
        std::fs::write(child.join("memory.max"), "max\n")?;
        std::fs::write(child.join("memory.high"), "max\n")?;
        std::fs::write(child.join("memory.current"), "50000000\n")?;
        assert_eq!(
            read_cgroup_v2_memory_at(nested_root.path(), "slice/container"),
            (Some(201_326_592), Some(120_000_000))
        );

        std::fs::write(child.join("memory.max"), "100000000\n")?;
        assert_eq!(
            read_cgroup_v2_memory_at(nested_root.path(), "slice/container"),
            (Some(100_000_000), Some(50_000_000))
        );

        std::fs::write(parent.join("memory.current"), "190000000\n")?;
        assert_eq!(
            read_cgroup_v2_memory_at(nested_root.path(), "slice/container"),
            (Some(201_326_592), Some(190_000_000))
        );

        std::fs::write(parent.join("memory.max"), "max\n")?;
        std::fs::write(child.join("memory.max"), "max\n")?;
        assert_eq!(
            read_cgroup_v2_memory_at(nested_root.path(), "slice/container"),
            (None, Some(50_000_000))
        );
        Ok(())
    }

    #[test]
    fn parses_linux_proc_cgroup_and_psi_records() {
        let meminfo = "MemTotal:       16384000 kB\nMemFree:         2000000 kB\nMemAvailable:    8192000 kB\n";
        assert_eq!(
            parse_proc_meminfo(meminfo),
            Some((16_384_000 * 1024, 8_192_000 * 1024))
        );
        assert_eq!(parse_proc_meminfo("MemTotal: 100 kB\n"), None);

        assert_eq!(
            parse_proc_statm_rss_bytes("1234 567 89 0 0 0 0\n", 4096),
            Some(567 * 4096)
        );
        assert_eq!(parse_proc_statm_rss_bytes("bad", 4096), None);
        assert_eq!(parse_proc_statm_rss_bytes("1 2 3", 0), None);

        assert_eq!(parse_cgroup_v2_memory_value("max\n"), None);
        assert_eq!(parse_cgroup_v2_memory_value("1048576\n"), Some(1_048_576));
        assert_eq!(parse_cgroup_v2_memory_value(""), None);

        let psi = "some avg10=12.34 avg60=5.67 avg300=1.23 total=999\nfull avg10=0.50 avg60=0.10 avg300=0.05 total=10\n";
        assert_eq!(parse_psi_some_avg10_millipct(psi), Some(12_340));
        assert_eq!(parse_psi_some_avg10_millipct("some avg10=0.05\n"), Some(50));
        assert_eq!(parse_psi_some_avg10_millipct("full avg10=1.00\n"), None);
    }

    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    #[test]
    fn os_pressure_probe_reports_real_host_telemetry() {
        let probe = OsPressureProbe::new();
        let mem = probe.memory_snapshot();
        assert!(mem.is_some());
        if let Some(snapshot) = mem {
            assert!(snapshot.total_bytes > 0);
            assert!(snapshot.available_bytes > 0);
            assert!(snapshot.process_rss_bytes.is_some_and(|rss| rss > 0));
        }
        assert!(process_rss_bytes(std::process::id()).is_some_and(|rss| rss > 0));

        let temp_dir = std::env::temp_dir();
        let disk = probe.disk_snapshot(&temp_dir);
        assert!(disk.is_some());
        if let Some(snapshot) = disk {
            assert!(snapshot.total_bytes > 0);
            assert!(snapshot.available_bytes <= snapshot.total_bytes);
        }
        let non_existent_child = temp_dir.join("docsight-pressure-missing-subdir");
        let missing_child_disk = probe.disk_snapshot(&non_existent_child);
        assert!(missing_child_disk.is_some_and(|snapshot| snapshot.total_bytes > 0));
        let relative_missing = std::path::Path::new("docsight-pressure-missing-relative-dir");
        let relative_disk = probe.disk_snapshot(relative_missing);
        assert!(relative_disk.is_some_and(|snapshot| snapshot.total_bytes > 0));
    }
}
