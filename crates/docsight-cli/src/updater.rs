use docsight_core::DocsightError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use zip::ZipArchive;

const DEFAULT_API_URL: &str =
    "https://api.github.com/repos/GustavoMartins123/DocSight/releases/latest";
const UPDATE_API_URL_ENV: &str = "DOCSIGHT_UPDATE_API_URL";
const UPDATE_STATE_DIR_ENV: &str = "DOCSIGHT_UPDATE_STATE_DIR";
const NO_UPDATE_CHECK_ENV: &str = "DOCSIGHT_NO_UPDATE_CHECK";
const FORCE_INTERACTIVE_ENV: &str = "DOCSIGHT_UPDATE_FORCE_INTERACTIVE";
const FORCE_CHECK_ENV: &str = "DOCSIGHT_UPDATE_FORCE_CHECK";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const CURRENT_TARGET: &str = env!("DOCSIGHT_BUILD_TARGET");
const STATE_SCHEMA: &str = "docsight.update-state/v1";
const MANIFEST_SCHEMA: &str = "docsight.release/v1";
const EXECUTABLE_SCHEMA: &str = "docsight.agent/v2";

pub(crate) enum StartupAction {
    Continue,
    ReexecUpdated(ExitCode),
}

pub(crate) enum BareStartupAction {
    Continue,
    Updated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
}

impl SemVer {
    fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.strip_prefix('v').unwrap_or(raw);
        let mut parts = trimmed.split('.');
        let major = parse_numeric_part(parts.next()?)?;
        let minor = parse_numeric_part(parts.next()?)?;
        let patch = parse_numeric_part(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }

    fn format_plain(self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn parse_numeric_part(part: &str) -> Option<u64> {
    if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if part.len() > 1 && part.starts_with('0') {
        return None;
    }
    part.parse::<u64>().ok()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateState {
    schema: String,
    checked_day: String,
    latest_version: String,
    release_url: String,
    skipped_version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    html_url: String,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone)]
struct ReleaseInfo {
    version: SemVer,
    version_text: String,
    release_url: String,
    archive_name: String,
    archive_url: String,
    checksum_url: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestRecord {
    path: String,
    size: u64,
    sha256: String,
    executable: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseManifest {
    schema: String,
    version: String,
    target: String,
    revision: String,
    toolchain: String,
    executable_schema: String,
    executable_sha256: String,
    files: Vec<ManifestRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptChoice {
    UpdateNow,
    SkipOnce,
    SkipVersion,
}

fn updater_error(message: impl Into<String>) -> DocsightError {
    DocsightError::BackendFailure {
        backend: "docsight-updater".to_owned(),
        message: message.into(),
    }
}

fn io_error(path: &Path, error: io::Error) -> DocsightError {
    DocsightError::Io {
        path: path.to_path_buf(),
        source: error,
    }
}

fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        let trimmed = value.trim();
        !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
    })
}

fn is_interactive_session() -> bool {
    if env_flag_enabled(FORCE_INTERACTIVE_ENV) {
        return true;
    }
    io::stdin().is_terminal() && io::stderr().is_terminal()
}

fn startup_checks_disabled() -> bool {
    env_flag_enabled(NO_UPDATE_CHECK_ENV) || env_flag_enabled("CI")
}

fn current_utc_day() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let days = (seconds / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn state_directory() -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os(UPDATE_STATE_DIR_ENV)
        && !custom.is_empty()
    {
        return Some(PathBuf::from(custom));
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("APPDATA"))
            .filter(|value| !value.is_empty())
            .map(|base| PathBuf::from(base).join("docsight"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(|home| PathBuf::from(home).join("Library/Caches/docsight"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|value| !value.is_empty()) {
            return Some(PathBuf::from(xdg).join("docsight"));
        }
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(|home| PathBuf::from(home).join(".cache/docsight"))
    }
}

fn state_file_path() -> Option<PathBuf> {
    state_directory().map(|dir| dir.join("update-check.json"))
}

fn read_state() -> Option<UpdateState> {
    let path = state_file_path()?;
    let bytes = fs::read(path).ok()?;
    let state: UpdateState = serde_json::from_slice(&bytes).ok()?;
    if state.schema != STATE_SCHEMA {
        return None;
    }
    Some(state)
}

fn write_state(state: &UpdateState) -> Result<(), DocsightError> {
    let Some(path) = state_file_path() else {
        return Ok(());
    };
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    fs::create_dir_all(parent).map_err(|error| io_error(parent, error))?;
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|error| updater_error(format!("failed to encode update state: {error}")))?;
    let mut staged =
        tempfile::NamedTempFile::new_in(parent).map_err(|error| io_error(parent, error))?;
    staged
        .write_all(&bytes)
        .and_then(|()| staged.write_all(b"\n"))
        .and_then(|()| staged.as_file().sync_all())
        .map_err(|error| io_error(parent, error))?;
    staged
        .persist(&path)
        .map_err(|error| io_error(&path, error.error))?;
    Ok(())
}

fn api_url() -> Result<(String, bool), DocsightError> {
    match std::env::var(UPDATE_API_URL_ENV) {
        Ok(custom) if !custom.trim().is_empty() => {
            let trimmed = custom.trim().to_owned();
            let allow_loopback_http = is_loopback_http_url(&trimmed);
            if !trimmed.starts_with("https://") && !allow_loopback_http {
                return Err(updater_error(
                    "update endpoint must use https:// (or loopback http:// for local testing)",
                ));
            }
            Ok((trimmed, allow_loopback_http))
        }
        _ => Ok((DEFAULT_API_URL.to_owned(), false)),
    }
}

fn is_loopback_http_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let port_part = if let Some(after) = authority.strip_prefix("[::1]") {
        after
    } else if let Some(after) = authority.strip_prefix("127.0.0.1") {
        after
    } else if let Some(after) = authority.strip_prefix("localhost") {
        after
    } else {
        return false;
    };
    match port_part {
        "" => true,
        _ => port_part
            .strip_prefix(':')
            .is_some_and(|port| !port.is_empty() && port.parse::<u16>().is_ok()),
    }
}

fn validate_download_url(url: &str, allow_loopback_http: bool) -> Result<(), DocsightError> {
    if url.starts_with("https://") {
        return Ok(());
    }
    if allow_loopback_http && is_loopback_http_url(url) {
        return Ok(());
    }
    Err(updater_error(format!(
        "refusing insecure update URL: {url}"
    )))
}

fn url_accepts_github_token(url: &str, allow_loopback_http: bool) -> bool {
    url.starts_with("https://api.github.com/")
        || url.starts_with("https://github.com/")
        || (allow_loopback_http && is_loopback_http_url(url))
}

fn build_http_agent(allow_loopback_http: bool) -> Agent {
    #[allow(deprecated)]
    let crypto = Arc::new(rustls::crypto::ring::default_provider());
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(crypto)
        .build();
    let config = Agent::config_builder()
        .https_only(!allow_loopback_http)
        .tls_config(tls)
        .user_agent(format!("docsight/{CURRENT_VERSION} ({CURRENT_TARGET})"))
        .build();
    Agent::new_with_config(config)
}

fn configured_github_token() -> Option<String> {
    std::env::var("GITHUB_TOKEN")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && !value.contains(['\r', '\n']))
}

fn expected_binary_name(target: &str) -> &'static str {
    if target == "x86_64-pc-windows-msvc" {
        "docsight.exe"
    } else {
        "docsight"
    }
}

fn fetch_latest_release() -> Result<ReleaseInfo, DocsightError> {
    let (endpoint, allow_loopback_http) = api_url()?;
    let agent = build_http_agent(allow_loopback_http);
    let mut request = agent
        .get(&endpoint)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(token) = configured_github_token()
        && url_accepts_github_token(&endpoint, allow_loopback_http)
    {
        request = request.header("Authorization", &format!("Bearer {token}"));
    }
    let response = request
        .call()
        .map_err(|error| updater_error(format!("failed to check for updates: {error}")))?;
    let mut reader = response.into_body().into_reader();
    let release: GitHubRelease = serde_json::from_reader(&mut reader)
        .map_err(|error| updater_error(format!("invalid release metadata response: {error}")))?;
    if release.draft || release.prerelease {
        return Err(updater_error("latest release is a draft or prerelease"));
    }
    let version = SemVer::parse(&release.tag_name).ok_or_else(|| {
        updater_error(format!(
            "release tag is not a valid version: {}",
            release.tag_name
        ))
    })?;
    let version_text = version.format_plain();
    validate_download_url(&release.html_url, allow_loopback_http)?;
    let archive_name = format!("docsight-{version_text}-{CURRENT_TARGET}.zip");
    let checksum_name = format!("{archive_name}.sha256");
    let archive_url = release
        .assets
        .iter()
        .find(|asset| asset.name == archive_name)
        .map(|asset| asset.browser_download_url.clone())
        .ok_or_else(|| {
            updater_error(format!(
                "release v{version_text} does not publish {archive_name}"
            ))
        })?;
    let checksum_url = release
        .assets
        .iter()
        .find(|asset| asset.name == checksum_name)
        .map(|asset| asset.browser_download_url.clone())
        .ok_or_else(|| {
            updater_error(format!(
                "release v{version_text} does not publish {checksum_name}"
            ))
        })?;
    validate_download_url(&archive_url, allow_loopback_http)?;
    validate_download_url(&checksum_url, allow_loopback_http)?;
    Ok(ReleaseInfo {
        version,
        version_text,
        release_url: release.html_url,
        archive_name,
        archive_url,
        checksum_url,
    })
}

fn is_lower_hex_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn parse_checksum_sidecar(text: &str, expected_filename: &str) -> Result<String, DocsightError> {
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.contains(['\r', '\n']) {
        return Err(updater_error(
            "checksum sidecar must contain exactly one line",
        ));
    }
    let Some((hash, filename)) = trimmed.split_once("  ") else {
        return Err(updater_error("checksum sidecar format is invalid"));
    };
    if filename != expected_filename {
        return Err(updater_error(format!(
            "checksum sidecar names {filename}, expected {expected_filename}"
        )));
    }
    if !is_lower_hex_sha256(hash) {
        return Err(updater_error(
            "checksum sidecar does not contain a valid SHA-256 digest",
        ));
    }
    Ok(hash.to_owned())
}

fn download_text(
    agent: &Agent,
    url: &str,
    allow_loopback_http: bool,
) -> Result<String, DocsightError> {
    validate_download_url(url, allow_loopback_http)?;
    let mut request = agent.get(url);
    if let Some(token) = configured_github_token()
        && url_accepts_github_token(url, allow_loopback_http)
    {
        request = request.header("Authorization", &format!("Bearer {token}"));
    }
    let response = request
        .call()
        .map_err(|error| updater_error(format!("failed to download {url}: {error}")))?;
    let mut body = String::new();
    response
        .into_body()
        .into_reader()
        .read_to_string(&mut body)
        .map_err(|error| updater_error(format!("failed to read {url}: {error}")))?;
    Ok(body)
}

fn stream_download_with_sha256(
    agent: &Agent,
    url: &str,
    destination: &Path,
    allow_loopback_http: bool,
) -> Result<String, DocsightError> {
    validate_download_url(url, allow_loopback_http)?;
    let mut request = agent.get(url);
    if let Some(token) = configured_github_token()
        && url_accepts_github_token(url, allow_loopback_http)
    {
        request = request.header("Authorization", &format!("Bearer {token}"));
    }
    let response = request
        .call()
        .map_err(|error| updater_error(format!("failed to download {url}: {error}")))?;
    let mut reader = response.into_body().into_reader();
    let mut file = File::create(destination).map_err(|error| io_error(destination, error))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 65_536];
    loop {
        let count = reader
            .read(&mut buffer)
            .map_err(|error| updater_error(format!("failed reading update archive: {error}")))?;
        if count == 0 {
            break;
        }
        let chunk = &buffer[..count];
        hasher.update(chunk);
        file.write_all(chunk)
            .map_err(|error| io_error(destination, error))?;
    }
    file.sync_all()
        .map_err(|error| io_error(destination, error))?;
    Ok(hex_lower(&hasher.finalize()))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn safe_relative_member(name: &str) -> Result<(), DocsightError> {
    if name.is_empty()
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains(['\\', '\0'])
    {
        return Err(updater_error(format!("unsafe archive member path: {name}")));
    }
    for component in Path::new(name).components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(updater_error(format!("unsafe archive member path: {name}")));
        }
    }
    Ok(())
}

fn u16_at(bytes: &[u8], offset: usize) -> Result<u16, DocsightError> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| updater_error("executable header offset overflow"))?;
    let slice: [u8; 2] = bytes
        .get(offset..end)
        .and_then(|raw| raw.try_into().ok())
        .ok_or_else(|| updater_error("executable header is truncated"))?;
    Ok(u16::from_le_bytes(slice))
}

fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, DocsightError> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| updater_error("executable header offset overflow"))?;
    let slice: [u8; 4] = bytes
        .get(offset..end)
        .and_then(|raw| raw.try_into().ok())
        .ok_or_else(|| updater_error("executable header is truncated"))?;
    Ok(u32::from_le_bytes(slice))
}

fn verify_executable_header(path: &Path, target: &str) -> Result<(), DocsightError> {
    let mut file = File::open(path).map_err(|error| io_error(path, error))?;
    let metadata = file.metadata().map_err(|error| io_error(path, error))?;
    if metadata.len() < 64 {
        return Err(updater_error("downloaded executable is truncated"));
    }
    let mut prefix = vec![0u8; 64];
    file.read_exact(&mut prefix)
        .map_err(|error| io_error(path, error))?;
    let valid = match target {
        "x86_64-unknown-linux-gnu" | "aarch64-unknown-linux-gnu" => {
            let machine = if target.starts_with("x86_64") {
                62
            } else {
                183
            };
            prefix.starts_with(b"\x7fELF\x02\x01")
                && matches!(u16_at(&prefix, 16)?, 2 | 3)
                && u16_at(&prefix, 18)? == machine
        }
        "x86_64-apple-darwin" | "aarch64-apple-darwin" => {
            let machine = if target.starts_with("x86_64") {
                0x0100_0007
            } else {
                0x0100_000C
            };
            prefix.starts_with(b"\xcf\xfa\xed\xfe")
                && u32_at(&prefix, 4)? == machine
                && u32_at(&prefix, 12)? == 2
        }
        "x86_64-pc-windows-msvc" => {
            let offset = u64::from(u32_at(&prefix, 60)?);
            let pe_end = offset
                .checked_add(26)
                .ok_or_else(|| updater_error("PE header offset overflow"))?;
            if offset < 64 || pe_end > metadata.len() {
                false
            } else {
                use std::io::Seek;
                file.seek(io::SeekFrom::Start(offset))
                    .map_err(|error| io_error(path, error))?;
                let mut pe = [0u8; 26];
                file.read_exact(&mut pe)
                    .map_err(|error| io_error(path, error))?;
                prefix.starts_with(b"MZ")
                    && &pe[0..4] == b"PE\0\0"
                    && u16_at(&pe, 4)? == 0x8664
                    && u16_at(&pe, 24)? == 0x20B
                    && u16_at(&pe, 22)? & 0x2000 == 0
            }
        }
        _ => false,
    };
    if !valid {
        return Err(updater_error(format!(
            "downloaded executable does not match target {target}"
        )));
    }
    Ok(())
}

fn stream_extract_verified(
    archive: &mut ZipArchive<File>,
    entry_name: &str,
    destination: &Path,
    expected_size: u64,
    expected_sha256: &str,
    executable: bool,
) -> Result<(), DocsightError> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|error| io_error(parent, error))?;
    }
    let mut entry = archive
        .by_name(entry_name)
        .map_err(|error| updater_error(format!("archive missing {entry_name}: {error}")))?;
    let mut file = File::create(destination).map_err(|error| io_error(destination, error))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 65_536];
    loop {
        let count = entry.read(&mut buffer).map_err(|error| {
            updater_error(format!("corrupt archive entry {entry_name}: {error}"))
        })?;
        if count == 0 {
            break;
        }
        let chunk = &buffer[..count];
        total = total
            .checked_add(count as u64)
            .ok_or_else(|| updater_error("archive entry byte count overflow"))?;
        if total > expected_size {
            return Err(updater_error(format!(
                "archive entry {entry_name} exceeds manifest size"
            )));
        }
        hasher.update(chunk);
        file.write_all(chunk)
            .map_err(|error| io_error(destination, error))?;
    }
    if total != expected_size {
        return Err(updater_error(format!(
            "archive entry {entry_name} size mismatch"
        )));
    }
    let actual_sha256 = hex_lower(&hasher.finalize());
    if actual_sha256 != expected_sha256 {
        return Err(updater_error(format!(
            "archive entry {entry_name} SHA-256 mismatch"
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o755 } else { 0o644 };
        file.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|error| io_error(destination, error))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    file.sync_all()
        .map_err(|error| io_error(destination, error))?;
    Ok(())
}

fn validate_archive_and_manifest(
    archive_path: &Path,
    expected_version: &str,
) -> Result<(String, ReleaseManifest, Vec<u8>), DocsightError> {
    let base = format!("docsight-{expected_version}-{CURRENT_TARGET}");
    let binary_name = expected_binary_name(CURRENT_TARGET);
    let manifest_entry_name = format!("{base}/release-manifest.json");
    let file = File::open(archive_path).map_err(|error| io_error(archive_path, error))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|error| updater_error(format!("invalid update zip archive: {error}")))?;
    if archive.is_empty() {
        return Err(updater_error("update archive is empty"));
    }
    let mut members: BTreeMap<String, (u64, u32)> = BTreeMap::new();
    let mut folded: BTreeSet<String> = BTreeSet::new();
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| updater_error(format!("corrupt archive entry: {error}")))?;
        let name = entry.name().to_owned();
        safe_relative_member(&name)?;
        if !folded.insert(name.to_ascii_lowercase()) {
            return Err(updater_error(format!(
                "archive contains colliding entry {name}"
            )));
        }
        let mode = entry
            .unix_mode()
            .ok_or_else(|| updater_error(format!("archive entry {name} lacks file mode")))?;
        if mode & 0o170000 != 0o100000 {
            return Err(updater_error(format!(
                "archive entry {name} is not a regular file"
            )));
        }
        if entry.size() == 0 {
            return Err(updater_error(format!("archive entry {name} is empty")));
        }
        members.insert(name, (entry.size(), mode));
    }
    if !members.contains_key(&manifest_entry_name) {
        return Err(updater_error("update archive lacks release-manifest.json"));
    }
    let mut manifest_bytes = Vec::new();
    archive
        .by_name(&manifest_entry_name)
        .map_err(|error| updater_error(format!("failed reading release manifest: {error}")))?
        .read_to_end(&mut manifest_bytes)
        .map_err(|error| updater_error(format!("failed reading release manifest: {error}")))?;
    let manifest: ReleaseManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| updater_error(format!("invalid release-manifest.json: {error}")))?;
    if manifest.schema != MANIFEST_SCHEMA {
        return Err(updater_error(format!(
            "unsupported release manifest schema: {}",
            manifest.schema
        )));
    }
    if manifest.version != expected_version {
        return Err(updater_error(format!(
            "manifest version {} does not match expected {expected_version}",
            manifest.version
        )));
    }
    if manifest.target != CURRENT_TARGET {
        return Err(updater_error(format!(
            "manifest target {} does not match {CURRENT_TARGET}",
            manifest.target
        )));
    }
    if manifest.executable_schema != EXECUTABLE_SCHEMA {
        return Err(updater_error(format!(
            "unsupported executable schema: {}",
            manifest.executable_schema
        )));
    }
    if !is_lower_hex_sha256(&manifest.executable_sha256)
        || manifest.revision.len() != 40
        || manifest.toolchain.is_empty()
    {
        return Err(updater_error(
            "release manifest identity fields are malformed",
        ));
    }
    let mut expected_entries = BTreeSet::from([manifest_entry_name]);
    let mut previous_path: Option<&str> = None;
    let mut found_executable = false;
    for record in &manifest.files {
        safe_relative_member(&record.path)?;
        if !is_lower_hex_sha256(&record.sha256) {
            return Err(updater_error(format!(
                "manifest digest is invalid for {}",
                record.path
            )));
        }
        if previous_path.is_some_and(|prev| prev >= record.path.as_str()) {
            return Err(updater_error(
                "manifest file paths must be sorted and unique",
            ));
        }
        previous_path = Some(&record.path);
        let full = format!("{base}/{}", record.path);
        if !expected_entries.insert(full.clone()) {
            return Err(updater_error("duplicate manifest path"));
        }
        let is_binary = record.path == binary_name;
        if record.executable != is_binary {
            return Err(updater_error("manifest executable mode is inconsistent"));
        }
        if is_binary {
            if record.sha256 != manifest.executable_sha256 {
                return Err(updater_error(
                    "manifest executable digest disagrees with file list",
                ));
            }
            found_executable = true;
        }
        let expected_mode = if is_binary { 0o100755 } else { 0o100644 };
        if members.get(&full) != Some(&(record.size, expected_mode)) {
            return Err(updater_error(format!(
                "archive metadata differs from manifest for {}",
                record.path
            )));
        }
    }
    if !found_executable {
        return Err(updater_error(format!(
            "release manifest omits {binary_name}"
        )));
    }
    let actual_entries: BTreeSet<String> = members.into_keys().collect();
    if expected_entries != actual_entries {
        return Err(updater_error(
            "update archive contains missing or undeclared members",
        ));
    }
    Ok((base, manifest, manifest_bytes))
}

fn resolve_target_executable() -> Result<PathBuf, DocsightError> {
    let raw =
        std::env::current_exe().map_err(|error| io_error(Path::new("<current_exe>"), error))?;
    if fs::symlink_metadata(&raw)
        .map_err(|error| io_error(&raw, error))?
        .file_type()
        .is_symlink()
    {
        fs::canonicalize(&raw).map_err(|error| io_error(&raw, error))
    } else {
        Ok(raw)
    }
}

#[cfg(windows)]
fn backup_executable_path(executable: &Path) -> Result<PathBuf, DocsightError> {
    let name = executable
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| updater_error("executable path has no filename"))?;
    Ok(executable.with_file_name(format!("{name}.old")))
}

#[cfg(windows)]
fn cleanup_previous_backup() {
    if let Ok(executable) = resolve_target_executable()
        && let Ok(backup) = backup_executable_path(&executable)
        && backup.exists()
    {
        let _ = fs::remove_file(backup);
    }
}

#[cfg(not(windows))]
fn cleanup_previous_backup() {}

fn replace_executable_atomically(
    staged_binary: &Path,
    target_executable: &Path,
) -> Result<(), DocsightError> {
    #[cfg(unix)]
    {
        fs::rename(staged_binary, target_executable)
            .map_err(|error| io_error(target_executable, error))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        let backup = backup_executable_path(target_executable)?;
        if backup.exists() {
            let _ = fs::remove_file(&backup);
        }
        fs::rename(target_executable, &backup)
            .map_err(|error| io_error(target_executable, error))?;
        if let Err(error) = fs::rename(staged_binary, target_executable) {
            let _ = fs::rename(&backup, target_executable);
            return Err(io_error(target_executable, error));
        }
        let _ = fs::remove_file(&backup);
        Ok(())
    }
}

fn replace_regular_file(staged: &Path, destination: &Path) -> Result<(), DocsightError> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|error| io_error(parent, error))?;
    }
    #[cfg(windows)]
    {
        if destination.exists() {
            let backup = backup_executable_path(destination)?;
            if backup.exists() {
                let _ = fs::remove_file(&backup);
            }
            fs::rename(destination, &backup).map_err(|error| io_error(destination, error))?;
            match fs::rename(staged, destination) {
                Ok(()) => {
                    let _ = fs::remove_file(&backup);
                    return Ok(());
                }
                Err(error) => {
                    let _ = fs::rename(&backup, destination);
                    return Err(io_error(destination, error));
                }
            }
        }
    }
    fs::rename(staged, destination).map_err(|error| io_error(destination, error))
}

fn download_and_install_release(release: &ReleaseInfo) -> Result<PathBuf, DocsightError> {
    let (_, allow_loopback_http) = api_url()?;
    let target_executable = resolve_target_executable()?;
    let install_dir = target_executable
        .parent()
        .ok_or_else(|| updater_error("cannot determine executable directory"))?;
    let stage = tempfile::Builder::new()
        .prefix(".docsight-update-")
        .tempdir_in(install_dir)
        .map_err(|error| io_error(install_dir, error))?;
    let agent = build_http_agent(allow_loopback_http);
    let sidecar_text = download_text(&agent, &release.checksum_url, allow_loopback_http)?;
    let expected_archive_sha256 = parse_checksum_sidecar(&sidecar_text, &release.archive_name)?;
    let archive_path = stage.path().join(&release.archive_name);
    let actual_archive_sha256 = stream_download_with_sha256(
        &agent,
        &release.archive_url,
        &archive_path,
        allow_loopback_http,
    )?;
    if actual_archive_sha256 != expected_archive_sha256 {
        return Err(updater_error(format!(
            "downloaded archive SHA-256 mismatch: expected {expected_archive_sha256}, got {actual_archive_sha256}"
        )));
    }
    let (base, manifest, manifest_bytes) =
        validate_archive_and_manifest(&archive_path, &release.version_text)?;
    let binary_name = expected_binary_name(CURRENT_TARGET);
    let binary_record = manifest
        .files
        .iter()
        .find(|record| record.path == binary_name && record.executable)
        .ok_or_else(|| updater_error("release manifest lacks binary record"))?;
    let archive_file = File::open(&archive_path).map_err(|error| io_error(&archive_path, error))?;
    let mut archive = ZipArchive::new(archive_file)
        .map_err(|error| updater_error(format!("failed reopening archive: {error}")))?;
    let staged_binary = stage.path().join(binary_name);
    stream_extract_verified(
        &mut archive,
        &format!("{base}/{binary_name}"),
        &staged_binary,
        binary_record.size,
        &binary_record.sha256,
        true,
    )?;
    verify_executable_header(&staged_binary, CURRENT_TARGET)?;

    let update_bundle_files = install_dir.join("release-manifest.json").is_file();
    let mut staged_siblings: Vec<(PathBuf, PathBuf)> = Vec::new();
    if update_bundle_files {
        let tree_root = stage.path().join("bundle");
        for record in &manifest.files {
            if record.executable {
                continue;
            }
            let staged_path = tree_root.join(&record.path);
            stream_extract_verified(
                &mut archive,
                &format!("{base}/{}", record.path),
                &staged_path,
                record.size,
                &record.sha256,
                false,
            )?;
            staged_siblings.push((staged_path, install_dir.join(&record.path)));
        }
        let staged_manifest = tree_root.join("release-manifest.json");
        if let Some(parent) = staged_manifest.parent() {
            fs::create_dir_all(parent).map_err(|error| io_error(parent, error))?;
        }
        let mut manifest_file =
            File::create(&staged_manifest).map_err(|error| io_error(&staged_manifest, error))?;
        manifest_file
            .write_all(&manifest_bytes)
            .and_then(|()| manifest_file.sync_all())
            .map_err(|error| io_error(&staged_manifest, error))?;
        staged_siblings.push((staged_manifest, install_dir.join("release-manifest.json")));
    }

    replace_executable_atomically(&staged_binary, &target_executable)?;
    for (staged_path, destination) in staged_siblings {
        replace_regular_file(&staged_path, &destination)?;
    }

    let _ = write_state(&UpdateState {
        schema: STATE_SCHEMA.to_owned(),
        checked_day: current_utc_day(),
        latest_version: release.version_text.clone(),
        release_url: release.release_url.clone(),
        skipped_version: None,
    });
    Ok(target_executable)
}

fn check_startup_candidate() -> Option<(SemVer, String, String, Option<ReleaseInfo>)> {
    let current = SemVer::parse(CURRENT_VERSION)?;
    let today = current_utc_day();
    let existing = read_state();
    let force_check = env_flag_enabled(FORCE_CHECK_ENV);
    let needs_refresh = force_check
        || existing
            .as_ref()
            .is_none_or(|state| state.checked_day != today);
    let skipped = existing
        .as_ref()
        .and_then(|state| state.skipped_version.clone());

    if needs_refresh {
        let release = fetch_latest_release().ok()?;
        let _ = write_state(&UpdateState {
            schema: STATE_SCHEMA.to_owned(),
            checked_day: today,
            latest_version: release.version_text.clone(),
            release_url: release.release_url.clone(),
            skipped_version: skipped.clone(),
        });
        if release.version > current && skipped.as_deref() != Some(release.version_text.as_str()) {
            return Some((
                release.version,
                release.version_text.clone(),
                release.release_url.clone(),
                Some(release),
            ));
        }
        return None;
    }

    let state = existing?;
    let latest = SemVer::parse(&state.latest_version)?;
    if latest > current && state.skipped_version.as_deref() != Some(state.latest_version.as_str()) {
        return Some((latest, state.latest_version, state.release_url, None));
    }
    None
}

fn prompt_startup_choice(
    latest_version: &str,
    release_url: &str,
) -> Result<PromptChoice, DocsightError> {
    let stderr = io::stderr();
    let stdin = io::stdin();
    let mut err = stderr.lock();
    let mut input = stdin.lock();
    writeln!(
        err,
        "\nUpdate available: {CURRENT_VERSION} -> {latest_version}\nRelease notes: {release_url}\n\n  1. Update now\n  2. Skip\n  3. Skip until next version\n"
    )
    .map_err(|error| io_error(Path::new("<stderr>"), error))?;
    let mut line = String::new();
    loop {
        write!(err, "Choose an option [1-3] (default: 2): ")
            .and_then(|()| err.flush())
            .map_err(|error| io_error(Path::new("<stderr>"), error))?;
        line.clear();
        let bytes = input
            .read_line(&mut line)
            .map_err(|error| io_error(Path::new("<stdin>"), error))?;
        if bytes == 0 {
            let _ = writeln!(err);
            return Ok(PromptChoice::SkipOnce);
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "1" | "y" | "yes" => return Ok(PromptChoice::UpdateNow),
            "" | "2" | "n" | "no" => return Ok(PromptChoice::SkipOnce),
            "3" => return Ok(PromptChoice::SkipVersion),
            _ => {
                writeln!(err, "Please enter 1, 2, or 3.")
                    .map_err(|error| io_error(Path::new("<stderr>"), error))?;
            }
        }
    }
}

fn record_skipped_version(latest_version: &str, release_url: &str) {
    let _ = write_state(&UpdateState {
        schema: STATE_SCHEMA.to_owned(),
        checked_day: current_utc_day(),
        latest_version: latest_version.to_owned(),
        release_url: release_url.to_owned(),
        skipped_version: Some(latest_version.to_owned()),
    });
}

fn execute_startup_update(
    latest_version: &str,
    cached_release: Option<ReleaseInfo>,
) -> Result<PathBuf, DocsightError> {
    let release = match cached_release {
        Some(release) => release,
        None => fetch_latest_release()?,
    };
    let current = SemVer::parse(CURRENT_VERSION)
        .ok_or_else(|| updater_error("current build version is invalid"))?;
    if release.version <= current {
        return Err(updater_error(format!(
            "release {latest_version} is no longer newer than {CURRENT_VERSION}"
        )));
    }
    let _ = writeln!(
        io::stderr(),
        "Downloading docsight {}...",
        release.version_text
    );
    let executable = download_and_install_release(&release)?;
    let _ = writeln!(
        io::stderr(),
        "Updated docsight {CURRENT_VERSION} -> {}.",
        release.version_text
    );
    Ok(executable)
}

pub(crate) fn maybe_prompt_on_bare_startup() -> Result<BareStartupAction, DocsightError> {
    if startup_checks_disabled() || !is_interactive_session() {
        return Ok(BareStartupAction::Continue);
    }
    cleanup_previous_backup();
    let Some((_, latest_version, release_url, cached_release)) = check_startup_candidate() else {
        return Ok(BareStartupAction::Continue);
    };
    match prompt_startup_choice(&latest_version, &release_url)? {
        PromptChoice::UpdateNow => {
            let _ = execute_startup_update(&latest_version, cached_release)?;
            Ok(BareStartupAction::Updated)
        }
        PromptChoice::SkipOnce => Ok(BareStartupAction::Continue),
        PromptChoice::SkipVersion => {
            record_skipped_version(&latest_version, &release_url);
            let _ = writeln!(
                io::stderr(),
                "Skipped update {latest_version} until a newer version is released."
            );
            Ok(BareStartupAction::Continue)
        }
    }
}

pub(crate) fn maybe_prompt_on_startup() -> Result<StartupAction, DocsightError> {
    if startup_checks_disabled() || !is_interactive_session() {
        return Ok(StartupAction::Continue);
    }
    cleanup_previous_backup();
    let Some((_, latest_version, release_url, cached_release)) = check_startup_candidate() else {
        return Ok(StartupAction::Continue);
    };
    match prompt_startup_choice(&latest_version, &release_url)? {
        PromptChoice::UpdateNow => {
            let executable = execute_startup_update(&latest_version, cached_release)?;
            let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
            let status = Command::new(&executable)
                .args(&args)
                .env(NO_UPDATE_CHECK_ENV, "1")
                .status()
                .map_err(|error| io_error(&executable, error))?;
            let code = status
                .code()
                .and_then(|value| u8::try_from(value).ok())
                .unwrap_or(1);
            Ok(StartupAction::ReexecUpdated(ExitCode::from(code)))
        }
        PromptChoice::SkipOnce => Ok(StartupAction::Continue),
        PromptChoice::SkipVersion => {
            record_skipped_version(&latest_version, &release_url);
            let _ = writeln!(
                io::stderr(),
                "Skipped update {latest_version} until a newer version is released."
            );
            Ok(StartupAction::Continue)
        }
    }
}

fn confirm_explicit_update(latest_version: &str, release_url: &str) -> Result<bool, DocsightError> {
    let stderr = io::stderr();
    let stdin = io::stdin();
    let mut err = stderr.lock();
    let mut input = stdin.lock();
    write!(
        err,
        "Update available: {CURRENT_VERSION} -> {latest_version}\nRelease notes: {release_url}\nInstall now? [y/N]: "
    )
    .and_then(|()| err.flush())
    .map_err(|error| io_error(Path::new("<stderr>"), error))?;
    let mut line = String::new();
    let bytes = input
        .read_line(&mut line)
        .map_err(|error| io_error(Path::new("<stdin>"), error))?;
    if bytes == 0 {
        return Ok(false);
    }
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

pub(crate) fn run_update_command(check_only: bool, assume_yes: bool) -> Result<(), DocsightError> {
    cleanup_previous_backup();
    let current = SemVer::parse(CURRENT_VERSION)
        .ok_or_else(|| updater_error("current build version is invalid"))?;
    let release = fetch_latest_release()?;
    let existing_skip = read_state().and_then(|state| state.skipped_version);
    let _ = write_state(&UpdateState {
        schema: STATE_SCHEMA.to_owned(),
        checked_day: current_utc_day(),
        latest_version: release.version_text.clone(),
        release_url: release.release_url.clone(),
        skipped_version: existing_skip,
    });
    let stdout = io::stdout();
    let mut out = stdout.lock();
    if release.version <= current {
        writeln!(out, "docsight {CURRENT_VERSION} is up to date.")
            .map_err(|error| io_error(Path::new("<stdout>"), error))?;
        return Ok(());
    }
    if check_only {
        writeln!(
            out,
            "Update available: {CURRENT_VERSION} -> {}\nRelease notes: {}\nRun `docsight update` to install.",
            release.version_text, release.release_url
        )
        .map_err(|error| io_error(Path::new("<stdout>"), error))?;
        return Ok(());
    }
    if !assume_yes && is_interactive_session() {
        drop(out);
        if !confirm_explicit_update(&release.version_text, &release.release_url)? {
            let mut out = io::stdout().lock();
            writeln!(out, "Update cancelled.")
                .map_err(|error| io_error(Path::new("<stdout>"), error))?;
            return Ok(());
        }
    } else {
        drop(out);
    }
    let _ = writeln!(
        io::stderr(),
        "Downloading docsight {}...",
        release.version_text
    );
    let _ = download_and_install_release(&release)?;
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "Updated docsight {CURRENT_VERSION} -> {}.",
        release.version_text
    )
    .map_err(|error| io_error(Path::new("<stdout>"), error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_ordering_reject_invalid_tags() {
        assert_eq!(
            SemVer::parse("v0.1.0"),
            Some(SemVer {
                major: 0,
                minor: 1,
                patch: 0
            })
        );
        assert!(SemVer::parse("0.2.0") > SemVer::parse("0.1.0"));
        assert!(SemVer::parse("1.0.0") > SemVer::parse("0.9.9"));
        assert_eq!(SemVer::parse("0.1.0-alpha.1"), None);
        assert_eq!(SemVer::parse("01.0.0"), None);
        assert_eq!(SemVer::parse("0.1"), None);
    }

    #[test]
    fn checksum_sidecar_parser_enforces_exact_format() {
        let digest = "a".repeat(64);
        let parsed = parse_checksum_sidecar(
            &format!("{digest}  docsight-0.2.0-x86_64-pc-windows-msvc.zip\n"),
            "docsight-0.2.0-x86_64-pc-windows-msvc.zip",
        );
        assert_eq!(parsed.ok().as_deref(), Some(digest.as_str()));
        assert!(parse_checksum_sidecar(&format!("{digest}  other.zip\n"), "expected.zip").is_err());
        assert!(parse_checksum_sidecar("not-a-hash  expected.zip\n", "expected.zip").is_err());
    }

    #[test]
    fn download_url_validation_blocks_non_loopback_http() {
        assert!(validate_download_url("https://github.com/org/repo", false).is_ok());
        assert!(validate_download_url("http://github.com/org/repo", false).is_err());
        assert!(validate_download_url("http://github.com/org/repo", true).is_err());
        assert!(validate_download_url("http://127.0.0.1:8080/test", false).is_err());
        assert!(validate_download_url("http://127.0.0.1:8080/test", true).is_ok());
        assert!(validate_download_url("http://[::1]:8080/test", true).is_ok());
        assert!(validate_download_url("http://127.0.0.1:8080@evil.com/test", true).is_err());
        assert!(validate_download_url("http://localhost@evil.com/test", true).is_err());
        assert!(!url_accepts_github_token(
            "http://127.0.0.1:8080@evil.com/test",
            true
        ));
    }
}
