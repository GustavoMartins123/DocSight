use docsight_core::{DocsightError, PressureProbe, ResourceBudget};
use docsight_layout::{
    FontDoctorReport, FontDoctorRequest, FontDoctorStatus, default_font_requests,
    font_doctor_report,
};
use docsight_worker::{
    ExecutionEnvironmentReport, OsPressureProbe, SandboxCapabilitiesReport, execution_environment,
    sandbox_capabilities,
};
use serde::Serialize;
use std::path::Path;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct CacheStatusReport {
    pub path: String,
    pub exists: bool,
    pub entry_count: u64,
    pub total_bytes: u64,
    pub quarantined_count: u64,
    pub temp_file_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_disk_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_disk_bytes: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct DoctorIntegrityReport {
    pub ready: bool,
    pub fonts_ok: bool,
    pub sandbox_ok: bool,
    pub temp_dir_ok: bool,
    pub cache_status: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct DoctorResult {
    pub schema: &'static str,
    pub mode: &'static str,
    pub fonts: FontDoctorReport,
    pub sandbox: SandboxCapabilitiesReport,
    pub environment: ExecutionEnvironmentReport,
    pub integrity: DoctorIntegrityReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheStatusReport>,
}

pub(crate) fn build_doctor_result(
    mode: &'static str,
    requests: Option<&[FontDoctorRequest]>,
    cache_dir: Option<&Path>,
    budget: &ResourceBudget,
) -> Result<DoctorResult, DocsightError> {
    let default_requests;
    let selected = match requests {
        Some(list) => list,
        None => {
            default_requests = default_font_requests();
            &default_requests
        }
    };
    let fonts = font_doctor_report(selected, budget)?;
    let sandbox = sandbox_capabilities();
    let environment = execution_environment(budget);
    let cache = cache_dir.map(inspect_cache_dir).transpose()?;
    let fonts_ok = !fonts.faces.is_empty()
        && fonts
            .resolutions
            .iter()
            .all(|entry| entry.status != FontDoctorStatus::Unavailable);
    let sandbox_ok = sandbox.supported && environment.sandbox_probe.available;
    let temp_dir_ok = environment.temp_dir.writable;
    let cache_status = match &cache {
        None => "not_configured",
        Some(report) if !report.exists => "absent",
        Some(report) if report.quarantined_count > 0 => "degraded",
        Some(_) => "healthy",
    };
    let integrity = DoctorIntegrityReport {
        ready: fonts_ok && sandbox_ok && temp_dir_ok && cache_status != "degraded",
        fonts_ok,
        sandbox_ok,
        temp_dir_ok,
        cache_status,
    };
    Ok(DoctorResult {
        schema: "docsight.doctor/v1",
        mode,
        fonts,
        sandbox,
        environment,
        integrity,
        cache,
    })
}

fn inspect_cache_dir(path: &Path) -> Result<CacheStatusReport, DocsightError> {
    let path_str = path.to_string_lossy().into_owned();
    let probe = OsPressureProbe::new();
    let exists = path.exists();
    if !exists {
        let disk = path
            .ancestors()
            .find(|candidate| candidate.exists())
            .and_then(|candidate| probe.disk_snapshot(candidate));
        return Ok(CacheStatusReport {
            path: path_str,
            exists: false,
            entry_count: 0,
            total_bytes: 0,
            quarantined_count: 0,
            temp_file_count: 0,
            free_disk_bytes: disk.map(|snap| snap.available_bytes),
            total_disk_bytes: disk.map(|snap| snap.total_bytes),
        });
    }
    let metadata = std::fs::metadata(path).map_err(|source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !metadata.is_dir() {
        return Err(DocsightError::InvalidArgument {
            message: format!("cache path {} is not a directory", path.display()),
        });
    }
    let mut entry_count = 0_u64;
    let mut total_bytes = 0_u64;
    let mut quarantined_count = 0_u64;
    let mut temp_file_count = 0_u64;
    let v1_dir = path.join("v1");
    let entries_dir = v1_dir.join("entries");
    let artifacts_dir = v1_dir.join("artifacts");
    let quarantine_dir = v1_dir.join("quarantine");
    let temp_dir = v1_dir.join("tmp");
    if entries_dir.is_dir()
        || artifacts_dir.is_dir()
        || quarantine_dir.is_dir()
        || temp_dir.is_dir()
    {
        if entries_dir.is_dir() {
            scan_dir_read_only(&entries_dir, &mut entry_count, Some(&mut total_bytes))?;
        }
        if artifacts_dir.is_dir() {
            scan_dir_read_only(&artifacts_dir, &mut entry_count, Some(&mut total_bytes))?;
        }
        if quarantine_dir.is_dir() {
            scan_dir_read_only(&quarantine_dir, &mut quarantined_count, None)?;
        }
        if temp_dir.is_dir() {
            scan_dir_read_only(&temp_dir, &mut temp_file_count, None)?;
        }
    } else {
        scan_dir_read_only(path, &mut entry_count, Some(&mut total_bytes))?;
    }
    let disk = probe.disk_snapshot(path);
    Ok(CacheStatusReport {
        path: path_str,
        exists: true,
        entry_count,
        total_bytes,
        quarantined_count,
        temp_file_count,
        free_disk_bytes: disk.map(|snap| snap.available_bytes),
        total_disk_bytes: disk.map(|snap| snap.total_bytes),
    })
}

fn scan_dir_read_only(
    dir: &Path,
    entry_count: &mut u64,
    mut total_bytes: Option<&mut u64>,
) -> Result<(), DocsightError> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let reader = std::fs::read_dir(&current).map_err(|source| DocsightError::Io {
            path: current.clone(),
            source,
        })?;
        for item in reader {
            let entry = item.map_err(|source| DocsightError::Io {
                path: current.clone(),
                source,
            })?;
            let file_type = entry.file_type().map_err(|source| DocsightError::Io {
                path: entry.path(),
                source,
            })?;
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() {
                *entry_count = entry_count.saturating_add(1);
                if let Some(bytes) = total_bytes.as_deref_mut() {
                    let meta = entry.metadata().map_err(|source| DocsightError::Io {
                        path: entry.path(),
                        source,
                    })?;
                    *bytes = bytes.saturating_add(meta.len());
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn format_doctor_human(result: &DoctorResult) -> String {
    let mut out = String::new();
    out.push_str(&format!("Font profile: {}\n", result.fonts.profile));
    out.push_str(&format!("Font fingerprint: {}\n", result.fonts.fingerprint));
    out.push_str(&format!(
        "Loaded faces: {} (external dir: {}, external files: {})\n\n",
        result.fonts.faces.len(),
        if result.fonts.external_dir_configured {
            "configured"
        } else {
            "none"
        },
        result.fonts.external_file_count
    ));
    let req_width = result
        .fonts
        .resolutions
        .iter()
        .map(|entry| entry.requested.len())
        .max()
        .unwrap_or(9)
        .max("Requested".len());
    let res_width = result
        .fonts
        .resolutions
        .iter()
        .map(|entry| entry.resolved.as_deref().unwrap_or("-").len())
        .max()
        .unwrap_or(8)
        .max("Resolved".len());
    out.push_str(&format!(
        "{:<req_width$}  {:<res_width$}  Status\n",
        "Requested", "Resolved"
    ));
    out.push_str(&format!(
        "{}  {}  ----------\n",
        "-".repeat(req_width),
        "-".repeat(res_width)
    ));
    for entry in &result.fonts.resolutions {
        let resolved = entry.resolved.as_deref().unwrap_or("-");
        let status = match entry.status {
            docsight_layout::FontDoctorStatus::Exact => "exact",
            docsight_layout::FontDoctorStatus::Substitute => "substitute",
            docsight_layout::FontDoctorStatus::Unavailable => "unavailable",
        };
        out.push_str(&format!(
            "{:<req_width$}  {:<res_width$}  {}\n",
            entry.requested, resolved, status
        ));
    }
    out.push_str(&format!(
        "\nSandbox: {} ({}) supported={}\n",
        result.sandbox.platform, result.sandbox.backend, result.sandbox.supported
    ));
    if !result.sandbox.enforced_controls.is_empty() {
        out.push_str(&format!(
            "Enforced controls: {}\n",
            result.sandbox.enforced_controls.join(", ")
        ));
    }
    if !result.sandbox.advisory_controls.is_empty() {
        out.push_str(&format!(
            "Advisory controls: {}\n",
            result.sandbox.advisory_controls.join(", ")
        ));
    }
    out.push_str(&format!(
        "\nEnvironment: {}/{} logical_cpus={} sandbox_worker={} sandbox_probe={} (available={} active={})\n",
        result.environment.os,
        result.environment.arch,
        result.environment.logical_cpus,
        result.environment.in_sandbox_worker,
        result.environment.sandbox_probe.detail,
        result.environment.sandbox_probe.available,
        result.environment.sandbox_probe.active
    ));
    out.push_str(&format!(
        "Memory pressure: {}",
        result.environment.memory.pressure_level
    ));
    if let Some(avail) = result.environment.memory.available_bytes {
        out.push_str(&format!(" available_bytes={avail}"));
    }
    if let Some(total) = result.environment.memory.total_bytes {
        out.push_str(&format!(" total_bytes={total}"));
    }
    if let Some(rss) = result.environment.memory.process_rss_bytes {
        out.push_str(&format!(" process_rss_bytes={rss}"));
    }
    if let Some(limit) = result.environment.memory.container_limit_bytes {
        out.push_str(&format!(" container_limit_bytes={limit}"));
    }
    out.push('\n');
    out.push_str(&format!(
        "Temp dir: writable={}",
        result.environment.temp_dir.writable
    ));
    if let Some(free) = result.environment.temp_dir.free_disk_bytes {
        out.push_str(&format!(" free_disk_bytes={free}"));
    }
    out.push('\n');
    out.push_str(&format!(
        "Integrity: ready={} fonts_ok={} sandbox_ok={} temp_dir_ok={} cache_status={}\n",
        result.integrity.ready,
        result.integrity.fonts_ok,
        result.integrity.sandbox_ok,
        result.integrity.temp_dir_ok,
        result.integrity.cache_status
    ));
    if let Some(cache) = &result.cache {
        out.push_str(&format!(
            "\nCache: exists={} path={} entries={} total_bytes={} quarantined={} temp_files={}",
            cache.exists,
            cache.path,
            cache.entry_count,
            cache.total_bytes,
            cache.quarantined_count,
            cache.temp_file_count
        ));
        if let Some(free) = cache.free_disk_bytes {
            out.push_str(&format!(" free_disk_bytes={free}"));
        }
        if let Some(total) = cache.total_disk_bytes {
            out.push_str(&format!(" total_disk_bytes={total}"));
        }
        out.push('\n');
    }
    out
}
