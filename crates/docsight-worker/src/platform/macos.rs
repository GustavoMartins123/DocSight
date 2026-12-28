#![allow(unsafe_code)]

use super::posix::{apply_cpu_limit, parse_paths};
use super::sandbox_failure;
use crate::{
    SANDBOX_READ_PATHS_ENV, SANDBOX_TEMP_PATH_ENV, SANDBOX_WRITE_PATHS_ENV, SandboxLimitsReport,
    SandboxPolicy,
};
use docsight_core::DocsightError;
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MEMORY_WATCHDOG_INTERVAL: Duration = Duration::from_millis(20);

const SYSTEM_READ_PATHS: [&str; 6] = [
    "/Library",
    "/private/etc/localtime",
    "/private/var/db/dyld",
    "/System",
    "/usr/lib",
    "/usr/share",
];

const ALLOWED_SYSCTL_NAMES: [&str; 13] = [
    "hw.activecpu",
    "hw.cachelinesize",
    "hw.logicalcpu",
    "hw.logicalcpu_max",
    "hw.memsize",
    "hw.ncpu",
    "hw.pagesize",
    "hw.physicalcpu",
    "kern.maxfilesperproc",
    "kern.osproductversion",
    "kern.osrelease",
    "kern.ostype",
    "kern.osversion",
];

const ALLOWED_MACH_SERVICES: [&str; 3] = [
    "com.apple.system.logger",
    "com.apple.system.opendirectoryd.libinfo",
    "com.apple.system.opendirectoryd.membership",
];

const SYSTEM_READ_DEVICES: [&str; 3] = ["/dev/null", "/dev/random", "/dev/urandom"];

const SYSTEM_ROOT_SYMLINKS: [&str; 3] = ["/etc", "/tmp", "/var"];

struct SeatbeltPath {
    path: PathBuf,
    is_dir: bool,
}

unsafe extern "C" {
    fn sandbox_init_with_parameters(
        profile: *const libc::c_char,
        flags: u64,
        parameters: *const *const libc::c_char,
        errorbuf: *mut *mut libc::c_char,
    ) -> libc::c_int;
    fn sandbox_free_error(errorbuf: *mut libc::c_char);
}

pub fn apply_resource_limits(policy: &SandboxPolicy) -> Result<SandboxLimitsReport, DocsightError> {
    let memory_enforced = match policy.max_memory_bytes {
        Some(limit) => arm_memory_watchdog(limit)?,
        None => false,
    };
    let cpu_enforced = match policy.cpu_timeout_secs {
        Some(secs) => apply_cpu_limit(secs),
        None => false,
    };
    if (policy.max_memory_bytes.is_some() && !memory_enforced)
        || (policy.cpu_timeout_secs.is_some() && !cpu_enforced)
    {
        return Err(sandbox_failure(
            "failed to enforce memory or CPU limits before sandbox installation",
        ));
    }

    install_seatbelt_profile()?;
    Ok(SandboxLimitsReport {
        memory_enforced,
        cpu_enforced,
        network_isolated: true,
        filesystem_isolated: true,
    })
}

fn arm_memory_watchdog(limit: u64) -> Result<bool, DocsightError> {
    physical_footprint()?;
    Ok(std::thread::Builder::new()
        .name("docsight-sandbox-memory-watchdog".to_owned())
        .spawn(move || {
            loop {
                std::thread::sleep(MEMORY_WATCHDOG_INTERVAL);
                match physical_footprint() {
                    Ok(footprint) if footprint <= limit => {}
                    _ => std::process::abort(),
                }
            }
        })
        .is_ok())
}

fn physical_footprint() -> Result<u64, DocsightError> {
    physical_footprint_for_pid(std::process::id())
}

pub(super) fn physical_footprint_for_pid(pid: u32) -> Result<u64, DocsightError> {
    let raw_pid = i32::try_from(pid)
        .map_err(|_| sandbox_failure("process identifier exceeds platform range"))?;
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let status = unsafe {
        libc::proc_pid_rusage(
            raw_pid,
            libc::RUSAGE_INFO_V4,
            (&mut info as *mut libc::rusage_info_v4).cast::<libc::rusage_info_t>(),
        )
    };
    if status != 0 {
        return Err(sandbox_failure(format!(
            "failed to measure the sandboxed worker memory footprint: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(info.ri_phys_footprint)
}

fn install_seatbelt_profile() -> Result<(), DocsightError> {
    let profile = seatbelt_profile()?;
    let profile = CString::new(profile)
        .map_err(|_| sandbox_failure("sandbox profile contains a NUL byte"))?;
    let mut errorbuf: *mut libc::c_char = std::ptr::null_mut();
    let parameters: [*const libc::c_char; 1] = [std::ptr::null()];
    let status = unsafe {
        sandbox_init_with_parameters(profile.as_ptr(), 0, parameters.as_ptr(), &mut errorbuf)
    };
    if status != 0 {
        let detail = if errorbuf.is_null() {
            "unknown sandbox profile error".to_owned()
        } else {
            let message = unsafe { CStr::from_ptr(errorbuf) }
                .to_string_lossy()
                .into_owned();
            unsafe { sandbox_free_error(errorbuf) };
            message
        };
        return Err(sandbox_failure(format!(
            "failed to install the seatbelt sandbox profile: {detail}"
        )));
    }
    Ok(())
}

fn seatbelt_profile() -> Result<String, DocsightError> {
    let read_paths = parse_paths(SANDBOX_READ_PATHS_ENV)?;
    let write_paths = parse_paths(SANDBOX_WRITE_PATHS_ENV)?;
    let temp_path = std::env::var_os(SANDBOX_TEMP_PATH_ENV).map(PathBuf::from);
    build_seatbelt_profile(&read_paths, &write_paths, temp_path.as_deref())
}

fn build_seatbelt_profile(
    read_paths: &[String],
    write_paths: &[String],
    temp_path: Option<&Path>,
) -> Result<String, DocsightError> {
    let mut canonical_reads = Vec::with_capacity(read_paths.len());
    for path in read_paths {
        let canonical = canonical_existing(Path::new(path))?;
        let is_dir = canonical.is_dir();
        canonical_reads.push(SeatbeltPath {
            path: canonical,
            is_dir,
        });
    }

    let mut writable = std::collections::BTreeSet::new();
    for path in write_paths {
        writable.insert(writable_directory(Path::new(path))?);
    }
    if let Some(temp_path) = temp_path {
        writable.insert(canonical_existing(temp_path)?);
    }

    let mut raw_paths =
        Vec::with_capacity(read_paths.len() + write_paths.len() + usize::from(temp_path.is_some()));
    for raw in read_paths.iter().chain(write_paths.iter()) {
        raw_paths.push(Path::new(raw));
    }
    if let Some(temp_path) = temp_path {
        raw_paths.push(temp_path);
    }
    let writable = writable.into_iter().collect::<Vec<_>>();
    render_seatbelt_profile(&raw_paths, &canonical_reads, &writable)
}

fn render_seatbelt_profile(
    raw_paths: &[&Path],
    canonical_reads: &[SeatbeltPath],
    writable: &[PathBuf],
) -> Result<String, DocsightError> {
    let mut metadata_ancestors = std::collections::BTreeSet::new();
    metadata_ancestors.insert(PathBuf::from("/"));
    for path in SYSTEM_ROOT_SYMLINKS {
        metadata_ancestors.insert(PathBuf::from(path));
    }
    for path in SYSTEM_READ_PATHS {
        collect_ancestors(Path::new(path), &mut metadata_ancestors);
    }
    for path in SYSTEM_READ_DEVICES {
        collect_ancestors(Path::new(path), &mut metadata_ancestors);
    }
    for raw in raw_paths {
        collect_ancestors(raw, &mut metadata_ancestors);
    }
    for entry in canonical_reads {
        collect_ancestors(&entry.path, &mut metadata_ancestors);
    }
    for path in writable {
        collect_ancestors(path, &mut metadata_ancestors);
    }

    let mut profile = String::from("(version 1)\n(deny default)\n(deny network*)\n");
    profile.push_str("(allow signal (target self))\n");
    profile.push_str("(allow process-info* (target self))\n");
    profile.push_str("(allow sysctl-read\n");
    for name in ALLOWED_SYSCTL_NAMES {
        profile.push_str(&format!("    (sysctl-name {})\n", quote(name)?));
    }
    profile.push_str(")\n");
    profile.push_str("(allow mach-lookup\n");
    for service in ALLOWED_MACH_SERVICES {
        profile.push_str(&format!("    (global-name {})\n", quote(service)?));
    }
    profile.push_str(")\n");
    profile.push_str("(allow file-read-metadata\n");
    for path in &metadata_ancestors {
        profile.push_str(&format!("    (literal {})\n", quote_path(path)?));
    }
    for path in SYSTEM_READ_PATHS {
        let rule = if Path::new(path).is_dir() {
            "subpath"
        } else {
            "literal"
        };
        profile.push_str(&format!("    ({rule} {})\n", quote(path)?));
    }
    for path in SYSTEM_READ_DEVICES {
        profile.push_str(&format!("    (literal {})\n", quote(path)?));
    }
    for entry in canonical_reads {
        let rule = if entry.is_dir { "subpath" } else { "literal" };
        profile.push_str(&format!("    ({rule} {})\n", quote_path(&entry.path)?));
    }
    for path in writable {
        profile.push_str(&format!("    (subpath {})\n", quote_path(path)?));
    }
    profile.push_str(")\n");
    profile.push_str("(allow file-read*\n");
    for path in SYSTEM_ROOT_SYMLINKS {
        profile.push_str(&format!("    (literal {})\n", quote(path)?));
    }
    for path in SYSTEM_READ_PATHS {
        let rule = if Path::new(path).is_dir() {
            "subpath"
        } else {
            "literal"
        };
        profile.push_str(&format!("    ({rule} {})\n", quote(path)?));
    }
    for path in SYSTEM_READ_DEVICES {
        profile.push_str(&format!("    (literal {})\n", quote(path)?));
    }
    for entry in canonical_reads {
        let rule = if entry.is_dir { "subpath" } else { "literal" };
        profile.push_str(&format!("    ({rule} {})\n", quote_path(&entry.path)?));
    }
    for path in writable {
        profile.push_str(&format!("    (subpath {})\n", quote_path(path)?));
    }
    profile.push_str(")\n");
    if !writable.is_empty() {
        profile.push_str("(allow file-write*\n");
        for path in writable {
            profile.push_str(&format!("    (subpath {})\n", quote_path(path)?));
        }
        profile.push_str(")\n");
    }
    Ok(profile)
}

fn collect_ancestors(path: &Path, out: &mut std::collections::BTreeSet<PathBuf>) {
    for ancestor in path.ancestors() {
        if !ancestor.as_os_str().is_empty() {
            out.insert(ancestor.to_path_buf());
        }
    }
}

fn canonical_existing(path: &Path) -> Result<PathBuf, DocsightError> {
    path.canonicalize().map_err(|error| {
        sandbox_failure(format!(
            "sandbox path {} is unavailable: {error}",
            path.display()
        ))
    })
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

fn quote_path(path: &Path) -> Result<String, DocsightError> {
    let text = path.to_str().ok_or_else(|| {
        sandbox_failure(format!(
            "sandbox path {} is not valid UTF-8",
            path.display()
        ))
    })?;
    quote(text)
}

fn quote(value: &str) -> Result<String, DocsightError> {
    if value.contains('\n') || value.contains('\0') {
        return Err(sandbox_failure(format!(
            "sandbox path {value} contains a character that cannot be expressed in a profile"
        )));
    }
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{escaped}\""))
}

#[cfg(test)]
mod tests {
    use super::{SeatbeltPath, build_seatbelt_profile, render_seatbelt_profile};
    use std::path::{Path, PathBuf};

    fn profile_section<'a>(
        profile: &'a str,
        header: &str,
    ) -> Result<&'a str, Box<dyn std::error::Error>> {
        let start = profile
            .find(header)
            .ok_or_else(|| format!("missing profile section {header}"))?;
        let body = &profile[start + header.len()..];
        let end = body
            .find("\n)\n")
            .ok_or_else(|| format!("unterminated profile section {header}"))?;
        Ok(&body[..end])
    }

    #[test]
    fn physical_footprint_reports_nonzero_bytes_for_current_process()
    -> Result<(), Box<dyn std::error::Error>> {
        let footprint = super::physical_footprint()?;
        assert!(footprint > 0);
        Ok(())
    }

    #[test]
    fn seatbelt_profile_allows_root_symlinks_and_separate_write_rules()
    -> Result<(), Box<dyn std::error::Error>> {
        let raw_temp = Path::new("/var/folders/ab/cd/T/temp-dir");
        let stage = PathBuf::from("/private/var/folders/ab/cd/T/stage-dir");
        let canonical_temp = PathBuf::from("/private/var/folders/ab/cd/T/temp-dir");
        let canonical_read = SeatbeltPath {
            path: PathBuf::from("/Users/test/input.pdf"),
            is_dir: false,
        };

        let profile = render_seatbelt_profile(
            &[raw_temp],
            &[canonical_read],
            &[stage.clone(), canonical_temp.clone()],
        )?;

        assert!(profile.starts_with("(version 1)\n(deny default)\n(deny network*)\n"));
        assert!(!profile.contains("(allow file-read* file-write*"));
        for root_symlink in ["/etc", "/tmp", "/var"] {
            assert!(!profile.contains(&format!("(subpath \"{root_symlink}\")")));
        }

        let metadata = profile_section(&profile, "(allow file-read-metadata\n")?;
        for literal in [
            "/",
            "/dev",
            "/etc",
            "/tmp",
            "/var",
            "/var/folders/ab/cd/T/temp-dir",
            "/private/var/folders/ab/cd/T/stage-dir",
        ] {
            assert!(
                metadata.contains(&format!("(literal \"{literal}\")")),
                "missing metadata literal {literal} in:\n{metadata}"
            );
        }

        let read = profile_section(&profile, "(allow file-read*\n")?;
        for expected in [
            "(literal \"/etc\")",
            "(literal \"/tmp\")",
            "(literal \"/var\")",
            "(literal \"/Users/test/input.pdf\")",
            "(subpath \"/private/var/folders/ab/cd/T/stage-dir\")",
            "(subpath \"/private/var/folders/ab/cd/T/temp-dir\")",
        ] {
            assert!(
                read.contains(expected),
                "missing read rule {expected} in:\n{read}"
            );
        }

        let write = profile_section(&profile, "(allow file-write*\n")?;
        for expected in [
            "(subpath \"/private/var/folders/ab/cd/T/stage-dir\")",
            "(subpath \"/private/var/folders/ab/cd/T/temp-dir\")",
        ] {
            assert!(
                write.contains(expected),
                "missing write rule {expected} in:\n{write}"
            );
        }
        Ok(())
    }

    #[test]
    fn build_seatbelt_profile_resolves_temp_and_write_directories()
    -> Result<(), Box<dyn std::error::Error>> {
        let stage = tempfile::tempdir()?;
        let temp = tempfile::tempdir()?;
        let stage_canonical = stage.path().canonicalize()?;
        let temp_canonical = temp.path().canonicalize()?;
        let write_paths = vec![stage.path().to_string_lossy().into_owned()];

        let profile = build_seatbelt_profile(&[], &write_paths, Some(temp.path()))?;
        let metadata = profile_section(&profile, "(allow file-read-metadata\n")?;
        let read = profile_section(&profile, "(allow file-read*\n")?;
        let write = profile_section(&profile, "(allow file-write*\n")?;

        assert!(metadata.contains("(literal \"/var\")"));
        assert!(read.contains("(literal \"/var\")"));
        assert!(write.contains(&format!("(subpath \"{}\")", stage_canonical.display())));
        assert!(write.contains(&format!("(subpath \"{}\")", temp_canonical.display())));
        Ok(())
    }
}
