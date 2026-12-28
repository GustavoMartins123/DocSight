use docsight_core::{DiskSpaceSnapshot, PressureProbe, SystemMemorySnapshot};
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Output};
use std::thread;

pub fn supports_peak_memory() -> bool {
    cfg!(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "macos"
    ))
}

pub fn read_self_peak_memory() -> io::Result<u64> {
    platform::read_self_peak_memory()
}

pub fn wait_with_output_and_peak_memory(child: Child) -> io::Result<(Output, u64)> {
    platform::wait_with_output_and_peak_memory(child)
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
        platform::memory_snapshot()
    }

    fn disk_snapshot(&self, path: &Path) -> Option<DiskSpaceSnapshot> {
        platform::disk_snapshot(path)
    }
}

fn spawn_pipe_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
) -> thread::JoinHandle<io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut reader) = pipe {
            reader.read_to_end(&mut buffer)?;
        }
        Ok(buffer)
    })
}

fn join_pipe_reader(handle: thread::JoinHandle<io::Result<Vec<u8>>>) -> io::Result<Vec<u8>> {
    handle
        .join()
        .map_err(|_| io::Error::other("benchmark pipe reader thread failed"))?
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod platform {
    use super::{join_pipe_reader, spawn_pipe_reader};
    use docsight_core::{DiskSpaceSnapshot, SystemMemorySnapshot};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Output};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    fn query_counters(handle: HANDLE) -> io::Result<PROCESS_MEMORY_COUNTERS_EX> {
        let size = u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>())
            .map_err(|_| io::Error::other("process memory counter size overflow"))?;
        let mut counters = PROCESS_MEMORY_COUNTERS_EX {
            cb: size,
            ..Default::default()
        };
        let ok = unsafe {
            K32GetProcessMemoryInfo(
                handle,
                (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX)
                    .cast::<PROCESS_MEMORY_COUNTERS>(),
                size,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(counters)
    }

    pub fn read_self_peak_memory() -> io::Result<u64> {
        let counters = query_counters(unsafe { GetCurrentProcess() })?;
        u64::try_from(counters.PeakWorkingSetSize)
            .map_err(|_| io::Error::other("peak working set conversion overflow"))
    }

    pub fn wait_with_output_and_peak_memory(mut child: Child) -> io::Result<(Output, u64)> {
        let stdout_handle = spawn_pipe_reader(child.stdout.take());
        let stderr_handle = spawn_pipe_reader(child.stderr.take());
        let status = child.wait()?;
        let counters = query_counters(child.as_raw_handle().cast())?;
        let peak_bytes = u64::try_from(counters.PeakWorkingSetSize)
            .map_err(|_| io::Error::other("peak working set conversion overflow"))?;
        let stdout = join_pipe_reader(stdout_handle)?;
        let stderr = join_pipe_reader(stderr_handle)?;
        Ok((
            Output {
                status,
                stdout,
                stderr,
            },
            peak_bytes,
        ))
    }

    pub fn memory_snapshot() -> Option<SystemMemorySnapshot> {
        let mut status = MEMORYSTATUSEX {
            dwLength: u32::try_from(std::mem::size_of::<MEMORYSTATUSEX>()).ok()?,
            ..Default::default()
        };
        if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
            return None;
        }
        let counters = query_counters(unsafe { GetCurrentProcess() }).ok();
        let process_rss_bytes = counters
            .as_ref()
            .and_then(|item| u64::try_from(item.WorkingSetSize).ok());
        Some(SystemMemorySnapshot {
            total_bytes: status.ullTotalPhys,
            available_bytes: status.ullAvailPhys,
            process_rss_bytes,
            cgroup_limit_bytes: None,
            cgroup_current_bytes: None,
            psi_some_avg10_millipct: None,
        })
    }

    fn nearest_existing_path(path: &Path) -> Option<PathBuf> {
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

    pub fn disk_snapshot(path: &Path) -> Option<DiskSpaceSnapshot> {
        let target = nearest_existing_path(path)?;
        let wide: Vec<u16> = target
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut available_bytes = 0_u64;
        let mut total_bytes = 0_u64;
        let mut free_bytes = 0_u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut available_bytes,
                &mut total_bytes,
                &mut free_bytes,
            )
        };
        if ok == 0 {
            return None;
        }
        Some(DiskSpaceSnapshot {
            available_bytes,
            total_bytes,
        })
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod platform {
    use super::{join_pipe_reader, spawn_pipe_reader};
    use docsight_core::{DiskSpaceSnapshot, SystemMemorySnapshot};
    use std::ffi::{c_int, c_long};
    use std::io;
    use std::os::unix::process::ExitStatusExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, ExitStatus, Output};

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct TimeVal {
        tv_sec: c_long,
        tv_usec: c_long,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rusage {
        ru_utime: TimeVal,
        ru_stime: TimeVal,
        ru_maxrss: c_long,
        rest: [c_long; 13],
    }

    unsafe extern "C" {
        fn wait4(pid: c_int, status: *mut c_int, options: c_int, rusage: *mut Rusage) -> c_int;
    }

    fn parse_status_kib(contents: &str, field: &str) -> Option<u64> {
        let line = contents.lines().find(|line| line.starts_with(field))?;
        let kib = line.split_ascii_whitespace().nth(1)?.parse::<u64>().ok()?;
        kib.checked_mul(1_024)
    }

    pub fn read_self_peak_memory() -> io::Result<u64> {
        let status = std::fs::read_to_string("/proc/self/status")?;
        parse_status_kib(&status, "VmHWM:")
            .ok_or_else(|| io::Error::other("missing VmHWM in /proc/self/status"))
    }

    pub fn wait_with_output_and_peak_memory(mut child: Child) -> io::Result<(Output, u64)> {
        let stdout_handle = spawn_pipe_reader(child.stdout.take());
        let stderr_handle = spawn_pipe_reader(child.stderr.take());
        let pid = c_int::try_from(child.id())
            .map_err(|_| io::Error::other("child process id overflow"))?;
        let mut raw_status: c_int = 0;
        let mut rusage = Rusage::default();
        loop {
            let reaped = unsafe { wait4(pid, &mut raw_status, 0, &mut rusage) };
            if reaped < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            break;
        }
        let peak_bytes = u64::try_from(rusage.ru_maxrss)
            .ok()
            .and_then(|kib| kib.checked_mul(1_024))
            .ok_or_else(|| io::Error::other("invalid ru_maxrss value"))?;
        let stdout = join_pipe_reader(stdout_handle)?;
        let stderr = join_pipe_reader(stderr_handle)?;
        let status = ExitStatus::from_raw(raw_status);
        drop(child);
        Ok((
            Output {
                status,
                stdout,
                stderr,
            },
            peak_bytes,
        ))
    }

    fn parse_proc_meminfo(contents: &str) -> Option<(u64, u64)> {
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
                value.checked_mul(1_024)?
            } else {
                value
            };
            if label == "MemTotal:" {
                total_bytes = Some(bytes);
            } else if label == "MemAvailable:" {
                available_bytes = Some(bytes);
            }
        }
        Some((total_bytes?, available_bytes?))
    }

    fn parse_cgroup_v2_path(contents: &str) -> Option<&str> {
        for line in contents.lines() {
            if let Some(rest) = line.strip_prefix("0::") {
                return Some(rest.trim().trim_start_matches('/'));
            }
        }
        None
    }

    fn parse_cgroup_value(contents: &str) -> Option<u64> {
        let trimmed = contents.trim();
        if trimmed.is_empty() || trimmed == "max" {
            return None;
        }
        trimmed.parse::<u64>().ok()
    }

    fn parse_psi_some_avg10_millipct(contents: &str) -> Option<u32> {
        for line in contents.lines() {
            let mut parts = line.split_whitespace();
            if parts.next() != Some("some") {
                continue;
            }
            for field in parts {
                let Some(raw) = field.strip_prefix("avg10=") else {
                    continue;
                };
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
                    frac_millis =
                        frac_millis.checked_add(u32::from(byte - b'0').checked_mul(scale)?)?;
                    scale /= 10;
                }
                return whole.checked_mul(1_000)?.checked_add(frac_millis);
            }
        }
        None
    }

    fn read_cgroup_v2_memory() -> (Option<u64>, Option<u64>) {
        let Ok(proc_cgroup) = std::fs::read_to_string("/proc/self/cgroup") else {
            return (None, None);
        };
        let Some(relative) = parse_cgroup_v2_path(&proc_cgroup) else {
            return (None, None);
        };
        let base = if relative.is_empty() {
            PathBuf::from("/sys/fs/cgroup")
        } else {
            Path::new("/sys/fs/cgroup").join(relative)
        };
        let current = std::fs::read_to_string(base.join("memory.current"))
            .ok()
            .and_then(|text| parse_cgroup_value(&text));
        let max_limit = std::fs::read_to_string(base.join("memory.max"))
            .ok()
            .and_then(|text| parse_cgroup_value(&text));
        let high_limit = std::fs::read_to_string(base.join("memory.high"))
            .ok()
            .and_then(|text| parse_cgroup_value(&text));
        let limit = match (max_limit, high_limit) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        (limit, current)
    }

    pub fn memory_snapshot() -> Option<SystemMemorySnapshot> {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        let (total_bytes, available_bytes) = parse_proc_meminfo(&meminfo)?;
        let process_rss_bytes = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| parse_status_kib(&status, "VmRSS:"));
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

    pub fn disk_snapshot(_path: &Path) -> Option<DiskSpaceSnapshot> {
        None
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod platform {
    use super::{join_pipe_reader, spawn_pipe_reader};
    use docsight_core::{DiskSpaceSnapshot, SystemMemorySnapshot};
    use std::ffi::{c_int, c_long};
    use std::io;
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::{Child, ExitStatus, Output};

    const RUSAGE_SELF: c_int = 0;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct TimeVal {
        tv_sec: i64,
        tv_usec: i32,
        pad: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rusage {
        ru_utime: TimeVal,
        ru_stime: TimeVal,
        ru_maxrss: c_long,
        rest: [c_long; 13],
    }

    unsafe extern "C" {
        fn getrusage(who: c_int, usage: *mut Rusage) -> c_int;
        fn wait4(pid: c_int, status: *mut c_int, options: c_int, rusage: *mut Rusage) -> c_int;
    }

    pub fn read_self_peak_memory() -> io::Result<u64> {
        let mut rusage = Rusage::default();
        if unsafe { getrusage(RUSAGE_SELF, &mut rusage) } != 0 {
            return Err(io::Error::last_os_error());
        }
        u64::try_from(rusage.ru_maxrss).map_err(|_| io::Error::other("invalid ru_maxrss value"))
    }

    pub fn wait_with_output_and_peak_memory(mut child: Child) -> io::Result<(Output, u64)> {
        let stdout_handle = spawn_pipe_reader(child.stdout.take());
        let stderr_handle = spawn_pipe_reader(child.stderr.take());
        let pid = c_int::try_from(child.id())
            .map_err(|_| io::Error::other("child process id overflow"))?;
        let mut raw_status: c_int = 0;
        let mut rusage = Rusage::default();
        loop {
            let reaped = unsafe { wait4(pid, &mut raw_status, 0, &mut rusage) };
            if reaped < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            break;
        }
        let peak_bytes = u64::try_from(rusage.ru_maxrss)
            .map_err(|_| io::Error::other("invalid ru_maxrss value"))?;
        let stdout = join_pipe_reader(stdout_handle)?;
        let stderr = join_pipe_reader(stderr_handle)?;
        let status = ExitStatus::from_raw(raw_status);
        drop(child);
        Ok((
            Output {
                status,
                stdout,
                stderr,
            },
            peak_bytes,
        ))
    }

    pub fn memory_snapshot() -> Option<SystemMemorySnapshot> {
        None
    }

    pub fn disk_snapshot(_path: &Path) -> Option<DiskSpaceSnapshot> {
        None
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
mod platform {
    use docsight_core::{DiskSpaceSnapshot, SystemMemorySnapshot};
    use std::io;
    use std::path::Path;
    use std::process::{Child, Output};

    pub fn read_self_peak_memory() -> io::Result<u64> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "peak-memory measurement is unavailable on this operating system",
        ))
    }

    pub fn wait_with_output_and_peak_memory(_child: Child) -> io::Result<(Output, u64)> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "peak-memory measurement is unavailable on this operating system",
        ))
    }

    pub fn memory_snapshot() -> Option<SystemMemorySnapshot> {
        None
    }

    pub fn disk_snapshot(_path: &Path) -> Option<DiskSpaceSnapshot> {
        None
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    #[test]
    fn native_peak_memory_is_positive_on_supported_hosts() -> Result<(), Box<dyn std::error::Error>>
    {
        use super::{read_self_peak_memory, supports_peak_memory};

        assert!(supports_peak_memory());
        let peak = read_self_peak_memory()?;
        assert!(peak > 0);
        Ok(())
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    #[test]
    fn pressure_probe_returns_live_memory_snapshot() {
        use super::OsPressureProbe;
        use docsight_core::PressureProbe;

        let probe = OsPressureProbe::new();
        let snapshot = probe.memory_snapshot();
        assert!(snapshot.is_some());
        if let Some(snapshot) = snapshot {
            assert!(snapshot.total_bytes > 0);
            assert!(snapshot.available_bytes > 0);
            assert!(snapshot.process_rss_bytes.is_some_and(|rss| rss > 0));
        }
    }
}
