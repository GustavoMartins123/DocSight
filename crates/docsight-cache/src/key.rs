use docsight_core::{
    DEFAULT_IO_WINDOW_BYTES, DocsightError, DocumentFormat, DocumentSource, IR_SCHEMA_VERSION,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

const KEY_SCHEMA: &str = "docsight.cache-key/v1";
const DOCUMENT_IR_ARTIFACT: &str = "document-ir";
const LOWER_HEX: &[u8; 16] = b"0123456789abcdef";

struct CachedExecutableDigest {
    canonical_path: PathBuf,
    size: u64,
    modified_ns: u128,
    sha256: String,
}

fn executable_digest_cache() -> &'static Mutex<Option<CachedExecutableDigest>> {
    static CACHE: OnceLock<Mutex<Option<CachedExecutableDigest>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineIdentity {
    pub executable_sha256: String,
    pub engine_version: String,
    pub ir_schema_version: String,
    pub layout_profile: String,
    pub layout_font_fingerprint: String,
}

impl EngineIdentity {
    pub fn for_executable(
        executable: &Path,
        layout_profile: &str,
        layout_font_fingerprint: &str,
    ) -> Result<Self, DocsightError> {
        Ok(Self {
            executable_sha256: file_sha256(executable)?,
            engine_version: env!("CARGO_PKG_VERSION").to_owned(),
            ir_schema_version: IR_SCHEMA_VERSION.to_owned(),
            layout_profile: layout_profile.to_owned(),
            layout_font_fingerprint: layout_font_fingerprint.to_owned(),
        })
    }

    pub fn for_cached_executable(
        executable: &Path,
        layout_profile: &str,
        layout_font_fingerprint: &str,
    ) -> Result<Self, DocsightError> {
        Ok(Self {
            executable_sha256: cached_executable_sha256(executable)?,
            engine_version: env!("CARGO_PKG_VERSION").to_owned(),
            ir_schema_version: IR_SCHEMA_VERSION.to_owned(),
            layout_profile: layout_profile.to_owned(),
            layout_font_fingerprint: layout_font_fingerprint.to_owned(),
        })
    }
}

pub fn cached_executable_sha256(path: &Path) -> Result<String, DocsightError> {
    let io_error = |source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    };
    let canonical_path = std::fs::canonicalize(path).map_err(io_error)?;
    let metadata = std::fs::metadata(&canonical_path).map_err(io_error)?;
    let size = metadata.len();
    let modified_ns = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos());

    if let Some(modified_ns) = modified_ns {
        let guard =
            executable_digest_cache()
                .lock()
                .map_err(|_| DocsightError::BackendFailure {
                    backend: "docsight-cache".to_owned(),
                    message: "executable digest cache lock is poisoned".to_owned(),
                })?;
        if let Some(cached) = guard.as_ref()
            && cached.canonical_path == canonical_path
            && cached.size == size
            && cached.modified_ns == modified_ns
        {
            return Ok(cached.sha256.clone());
        }
    }

    let sha256 = file_sha256(&canonical_path)?;
    if let Some(modified_ns) = modified_ns {
        let mut guard =
            executable_digest_cache()
                .lock()
                .map_err(|_| DocsightError::BackendFailure {
                    backend: "docsight-cache".to_owned(),
                    message: "executable digest cache lock is poisoned".to_owned(),
                })?;
        *guard = Some(CachedExecutableDigest {
            canonical_path,
            size,
            modified_ns,
            sha256: sha256.clone(),
        });
    }
    Ok(sha256)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheKey {
    pub schema: String,
    pub artifact: String,
    pub document_sha256: String,
    pub document_format: DocumentFormat,
    pub engine: EngineIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_binding: Option<String>,
}

impl CacheKey {
    pub fn document_ir(source: &DocumentSource, engine: &EngineIdentity) -> Self {
        Self {
            schema: KEY_SCHEMA.to_owned(),
            artifact: DOCUMENT_IR_ARTIFACT.to_owned(),
            document_sha256: source.sha256().to_owned(),
            document_format: source.format(),
            engine: engine.clone(),
            password_binding: None,
        }
    }

    pub fn with_password_binding(mut self, binding: Option<String>) -> Self {
        self.password_binding = binding;
        self
    }

    pub fn without_password_binding(&self) -> Self {
        let mut copy = self.clone();
        copy.password_binding = None;
        copy
    }

    pub fn digest_bytes(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        update_len_prefixed(&mut hasher, self.schema.as_bytes());
        update_len_prefixed(&mut hasher, self.artifact.as_bytes());
        update_len_prefixed(&mut hasher, self.document_sha256.as_bytes());
        hasher.update([match self.document_format {
            DocumentFormat::Docx => 0_u8,
            DocumentFormat::Pdf => 1_u8,
        }]);
        update_len_prefixed(&mut hasher, self.engine.executable_sha256.as_bytes());
        update_len_prefixed(&mut hasher, self.engine.engine_version.as_bytes());
        update_len_prefixed(&mut hasher, self.engine.ir_schema_version.as_bytes());
        update_len_prefixed(&mut hasher, self.engine.layout_profile.as_bytes());
        update_len_prefixed(&mut hasher, self.engine.layout_font_fingerprint.as_bytes());
        if let Some(binding) = &self.password_binding {
            hasher.update([1_u8]);
            update_len_prefixed(&mut hasher, binding.as_bytes());
        }
        hasher.finalize().into()
    }

    pub fn digest(&self) -> Result<String, DocsightError> {
        Ok(hex(&self.digest_bytes()))
    }

    pub fn is_well_formed(&self) -> bool {
        self.schema == KEY_SCHEMA
            && self.artifact == DOCUMENT_IR_ARTIFACT
            && is_sha256(&self.document_sha256)
            && is_sha256(&self.engine.executable_sha256)
            && self.password_binding.as_deref().is_none_or(is_sha256)
    }
}

pub(crate) fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut encoded = Vec::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        encoded.push(LOWER_HEX[usize::from(byte >> 4)]);
        encoded.push(LOWER_HEX[usize::from(byte & 0x0f)]);
    }
    String::from_utf8(encoded).unwrap_or_default()
}

pub(crate) fn decode_sha256(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 {
        return None;
    }
    let mut out = [0_u8; 32];
    let raw = value.as_bytes();
    for (idx, slot) in out.iter_mut().enumerate() {
        let high = hex_nibble(raw[idx * 2])?;
        let low = hex_nibble(raw[idx * 2 + 1])?;
        *slot = (high << 4) | low;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

pub(crate) fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn file_sha256(path: &Path) -> Result<String, DocsightError> {
    let io_error = |source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut file = File::open(path).map_err(io_error)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
    loop {
        let read = file.read(&mut buffer).map_err(io_error)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}
