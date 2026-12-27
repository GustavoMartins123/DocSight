pub mod artifacts;
pub mod budget;
pub mod canonical;
pub mod evidence;
mod glyph;
pub mod hash;
pub mod index;
pub mod intern;
pub mod io;
pub mod ir;
pub mod jpeg;
pub mod lru;
mod numbering;
pub mod object;
pub mod png;
pub mod pool;
pub mod pressure;

pub use artifacts::*;
pub use budget::*;
pub use canonical::*;
pub use evidence::*;
pub use glyph::*;
pub use hash::*;
pub use index::*;
pub use intern::*;
pub use io::*;
pub use ir::*;
pub use jpeg::*;
pub use lru::*;
pub use numbering::format_ooxml_number;
pub use object::*;
pub use png::*;
pub use pool::*;
pub use pressure::*;
use serde::de::{Error as DeError, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt::{Display, Formatter};
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use thiserror::Error;

pub const MAX_INSPECT_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_RASTER_OUTPUT_BYTES: u64 = 75_000_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DocumentFormat {
    Docx,
    Pdf,
}

impl Display for DocumentFormat {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Docx => formatter.write_str("DOCX"),
            Self::Pdf => formatter.write_str("PDF"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code: String,
    pub severity: DiagnosticSeverity,
    pub message: String,
    pub effect: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<ObjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    /// Number of identical diagnostics an output merged into this one. The IR never sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrences: Option<u32>,
}

impl Diagnostic {
    pub fn warning(code: &str, message: String, effect: &str) -> Self {
        Self {
            code: code.to_owned(),
            severity: DiagnosticSeverity::Warning,
            message,
            effect: effect.to_owned(),
            object: None,
            page: None,
            occurrences: None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ErrorLocation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
}

impl Display for ErrorLocation {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let mut fields = Vec::new();
        if let Some(page) = self.page {
            fields.push(format!("page {page}"));
        }
        if let Some(object) = &self.object {
            fields.push(format!("object {object}"));
        }
        if let Some(operator) = &self.operator {
            fields.push(format!("operator {operator}"));
        }
        if let Some(offset) = self.offset {
            fields.push(format!("offset {offset}"));
        }
        formatter.write_str(&fields.join(", "))
    }
}

#[derive(Debug, Error)]
pub enum DocsightError {
    #[error("required font {font:?} is unavailable in the configured font book")]
    FontUnavailable {
        font: FontRequirement,
        location: Option<ErrorLocation>,
    },
    #[error("invalid argument: {message}")]
    InvalidArgument { message: String },
    #[error("access denied by policy: {operation}")]
    AccessDenied { operation: String },
    #[error("I/O operation failed for {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("document format is not supported or cannot be identified from its bytes")]
    UnsupportedFormat,
    #[error("resource limit exceeded for {resource}: maximum {limit}")]
    ResourceLimit { resource: String, limit: u64 },
    #[error("malformed document: {message}")]
    MalformedDocument { message: String },
    #[error("malformed document at {location}: {message}")]
    MalformedDocumentAt {
        message: String,
        location: ErrorLocation,
    },
    #[error("verification failed: {message}")]
    VerificationFailed { message: String },
    #[error("encrypted documents require a password and are not supported")]
    EncryptedDocument,
    #[error("encrypted OOXML package detected inside an OLE2 container")]
    EncryptedPackage,
    #[error("{backend} backend failed: {message}")]
    BackendFailure { backend: String, message: String },
    #[error("{operation} is not supported for {format} documents")]
    UnsupportedOperation {
        operation: String,
        format: DocumentFormat,
    },
    #[error("feature is not supported: {feature}")]
    UnsupportedFeature { feature: String },
    #[error("object was not found: {object}")]
    ObjectNotFound { object: String },
}

impl DocsightError {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::InvalidArgument { .. } | Self::AccessDenied { .. } => 2,
            Self::UnsupportedFormat | Self::UnsupportedOperation { .. } => 10,
            Self::MalformedDocument { .. }
            | Self::MalformedDocumentAt { .. }
            | Self::VerificationFailed { .. } => 11,
            Self::EncryptedDocument | Self::EncryptedPackage => 12,
            Self::ResourceLimit { .. } => 13,
            Self::UnsupportedFeature { .. } => 20,
            Self::ObjectNotFound { .. } => 21,
            Self::BackendFailure { .. } | Self::FontUnavailable { .. } => 30,
            Self::Io { .. } => 40,
        }
    }

    pub fn diagnostic(&self) -> Diagnostic {
        let (code, effect) = match self {
            Self::InvalidArgument { .. } => ("USAGE", "the requested operation was not performed"),
            Self::AccessDenied { .. } => (
                "ACCESS_DENIED",
                "the operation was not performed; policy changes require operator authorization",
            ),
            Self::UnsupportedFormat => ("UNSUPPORTED_FORMAT", "the document was not inspected"),
            Self::UnsupportedOperation { .. } => (
                "UNSUPPORTED_FORMAT",
                "the requested operation was not performed",
            ),
            Self::UnsupportedFeature { .. } => (
                "LAYOUT_PARTIAL",
                "the requested result requires unsupported layout or rendering behavior",
            ),
            Self::MalformedDocument { .. } | Self::MalformedDocumentAt { .. } => (
                "MALFORMED_DOCUMENT",
                "the document was rejected during parsing",
            ),
            Self::VerificationFailed { .. } => (
                "VERIFICATION_FAILED",
                "the artifact did not reproduce its claimed evidence",
            ),
            Self::EncryptedDocument => ("ENCRYPTED", "the document was rejected before inspection"),
            Self::EncryptedPackage => ("ENCRYPTED", "the document was rejected before inspection"),
            Self::ResourceLimit { .. } => (
                "RESOURCE_LIMIT",
                "the operation stopped at a declared resource limit; no complete result was produced",
            ),
            Self::ObjectNotFound { .. } => ("OBJECT_NOT_FOUND", "no document object was returned"),
            Self::BackendFailure { .. } => (
                "BACKEND_FAILURE",
                "the requested operation could not be completed",
            ),
            Self::FontUnavailable { .. } => (
                "FONT_UNAVAILABLE",
                "layout stopped because the exact requested font face is missing; no font substitution was performed",
            ),
            Self::Io { .. } => ("IO_ERROR", "the requested file could not be read"),
        };
        let page = self.error_location().and_then(|location| location.page);
        Diagnostic {
            code: code.to_owned(),
            severity: DiagnosticSeverity::Error,
            message: self.to_string(),
            effect: effect.to_owned(),
            object: None,
            page,
            occurrences: None,
        }
    }

    pub fn with_error_location(self, location: ErrorLocation) -> Self {
        match self {
            Self::FontUnavailable { font, .. } => Self::FontUnavailable {
                font,
                location: Some(location),
            },
            Self::MalformedDocument { message } => Self::MalformedDocumentAt { message, location },
            Self::MalformedDocumentAt {
                message,
                location: existing,
            } => Self::MalformedDocumentAt {
                message,
                location: ErrorLocation {
                    page: location.page.or(existing.page),
                    object: location.object.or(existing.object),
                    operator: location.operator.or(existing.operator),
                    offset: location.offset.or(existing.offset),
                },
            },
            error => error,
        }
    }

    pub fn error_location(&self) -> Option<&ErrorLocation> {
        match self {
            Self::FontUnavailable { location, .. } => location.as_ref(),
            Self::MalformedDocumentAt { location, .. } => Some(location),
            _ => None,
        }
    }

    pub fn font_requirement(&self) -> Option<&FontRequirement> {
        match self {
            Self::FontUnavailable { font, .. } => Some(font),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FontRequirement {
    pub family: String,
    pub bold: bool,
    pub italic: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ErrorCatalogEntry {
    pub code: &'static str,
    pub exit_code: u8,
    pub meaning: &'static str,
}

pub const SUCCESS_EXIT_CODE: u8 = 0;

pub const ERROR_CATALOG: &[ErrorCatalogEntry] = &[
    ErrorCatalogEntry {
        code: "ACCESS_DENIED",
        exit_code: 2,
        meaning: "the configured access policy denied the operation",
    },
    ErrorCatalogEntry {
        code: "USAGE",
        exit_code: 2,
        meaning: "the invocation or its arguments were rejected",
    },
    ErrorCatalogEntry {
        code: "UNSUPPORTED_FORMAT",
        exit_code: 10,
        meaning: "the document format, or the requested operation for that format, is not supported",
    },
    ErrorCatalogEntry {
        code: "MALFORMED_DOCUMENT",
        exit_code: 11,
        meaning: "the document was rejected during parsing",
    },
    ErrorCatalogEntry {
        code: "VERIFICATION_FAILED",
        exit_code: 11,
        meaning: "an artifact did not reproduce its claimed evidence",
    },
    ErrorCatalogEntry {
        code: "ENCRYPTED",
        exit_code: 12,
        meaning: "the document is encrypted and was rejected before inspection",
    },
    ErrorCatalogEntry {
        code: "RESOURCE_LIMIT",
        exit_code: 13,
        meaning: "a declared resource limit was exceeded",
    },
    ErrorCatalogEntry {
        code: "LAYOUT_PARTIAL",
        exit_code: 20,
        meaning: "the result requires layout or rendering behavior that is not supported",
    },
    ErrorCatalogEntry {
        code: "OBJECT_NOT_FOUND",
        exit_code: 21,
        meaning: "the requested object id does not exist in the document",
    },
    ErrorCatalogEntry {
        code: "BACKEND_FAILURE",
        exit_code: 30,
        meaning: "an internal backend could not complete the operation",
    },
    ErrorCatalogEntry {
        code: "FONT_UNAVAILABLE",
        exit_code: 30,
        meaning: "the exact font face required for layout is unavailable; substitution is disabled",
    },
    ErrorCatalogEntry {
        code: "IO_ERROR",
        exit_code: 40,
        meaning: "the file could not be read",
    },
];

pub struct DocumentSource {
    source: Arc<dyn ByteSource>,
    size_bytes: u64,
    format: DocumentFormat,
    digest: String,
    materialized: OnceLock<Arc<[u8]>>,
}

impl Clone for DocumentSource {
    fn clone(&self) -> Self {
        let materialized = OnceLock::new();
        if let Some(cached) = self.materialized.get() {
            let _ = materialized.set(Arc::clone(cached));
        }
        Self {
            source: Arc::clone(&self.source),
            size_bytes: self.size_bytes,
            format: self.format,
            digest: self.digest.clone(),
            materialized,
        }
    }
}

impl std::fmt::Debug for DocumentSource {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DocumentSource")
            .field("size_bytes", &self.size_bytes)
            .field("format", &self.format)
            .field("digest", &self.digest)
            .field("materialized", &self.materialized.get().is_some())
            .finish()
    }
}

impl PartialEq for DocumentSource {
    fn eq(&self, other: &Self) -> bool {
        self.format == other.format
            && self.size_bytes == other.size_bytes
            && self.digest == other.digest
    }
}

impl Eq for DocumentSource {}

impl DocumentSource {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DocsightError> {
        Self::open_with_optional_limit(path, None)
    }

    pub fn open_streaming(path: impl AsRef<Path>) -> Result<Self, DocsightError> {
        Self::open_with_optional_limit(path, None)
    }

    pub fn open_with_limit(path: impl AsRef<Path>, limit: u64) -> Result<Self, DocsightError> {
        Self::open_with_optional_limit(path, Some(limit))
    }

    pub fn open_with_optional_limit(
        path: impl AsRef<Path>,
        max_bytes: Option<u64>,
    ) -> Result<Self, DocsightError> {
        let path = path.as_ref();
        let mut file = File::open(path).map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let metadata = file.metadata().map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if metadata.is_file() {
            if let Some(limit) = max_bytes
                && metadata.len() > limit
            {
                return Err(DocsightError::ResourceLimit {
                    resource: "document bytes".to_owned(),
                    limit,
                });
            }
            let file_source = FileByteSource::from_shared_file(
                Arc::new(file),
                metadata.len(),
                Some(path.to_path_buf()),
            );
            let source: Arc<dyn ByteSource> = Arc::new(file_source);
            let format = sniff_format_from_source(&*source)?;
            let digest = source
                .stream_sha256_hex()
                .map_err(|error| DocsightError::Io {
                    path: path.to_path_buf(),
                    source: error,
                })?;
            return Ok(Self {
                size_bytes: source.len(),
                source,
                format,
                digest,
                materialized: OnceLock::new(),
            });
        }
        if let Some(limit) = max_bytes {
            let mut bytes = Vec::new();
            file.take(limit.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|source| DocsightError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
            if bytes.len() as u64 > limit {
                return Err(DocsightError::ResourceLimit {
                    resource: "document bytes".to_owned(),
                    limit,
                });
            }
            return Self::from_bytes(bytes);
        }
        let mut temp = tempfile::tempfile().map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; io::DEFAULT_IO_WINDOW_BYTES];
        let mut total = 0_u64;
        loop {
            let read = match file.read(&mut buffer) {
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(source) => {
                    return Err(DocsightError::Io {
                        path: path.to_path_buf(),
                        source,
                    });
                }
            };
            if read == 0 {
                break;
            }
            let read_u64 = u64::try_from(read).map_err(|_| DocsightError::ResourceLimit {
                resource: "document bytes".to_owned(),
                limit: u64::MAX,
            })?;
            total = total
                .checked_add(read_u64)
                .ok_or_else(|| DocsightError::ResourceLimit {
                    resource: "document bytes".to_owned(),
                    limit: u64::MAX,
                })?;
            hasher.update(&buffer[..read]);
            std::io::Write::write_all(&mut temp, &buffer[..read]).map_err(|source| {
                DocsightError::Io {
                    path: path.to_path_buf(),
                    source,
                }
            })?;
        }
        let file_source =
            FileByteSource::from_shared_file(Arc::new(temp), total, Some(path.to_path_buf()));
        let source: Arc<dyn ByteSource> = Arc::new(file_source);
        let format = sniff_format_from_source(&*source)?;
        let digest = io::encode_lower_hex(&hasher.finalize());
        Ok(Self {
            size_bytes: total,
            source,
            format,
            digest,
            materialized: OnceLock::new(),
        })
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, DocsightError> {
        let size_bytes = bytes.len() as u64;
        let digest = sha256_hex(&bytes);
        let source: Arc<dyn ByteSource> = Arc::new(MemByteSource::from(bytes));
        let format = sniff_format_from_source(&*source)?;
        Ok(Self {
            source,
            size_bytes,
            format,
            digest,
            materialized: OnceLock::new(),
        })
    }

    pub fn from_byte_source(source: Arc<dyn ByteSource>) -> Result<Self, DocsightError> {
        let format = sniff_format_from_source(&*source)?;
        let digest = source
            .stream_sha256_hex()
            .map_err(|error| DocsightError::Io {
                path: PathBuf::from("<source>"),
                source: error,
            })?;
        Ok(Self {
            size_bytes: source.len(),
            source,
            format,
            digest,
            materialized: OnceLock::new(),
        })
    }

    pub fn source(&self) -> &Arc<dyn ByteSource> {
        &self.source
    }

    pub fn is_materialized(&self) -> bool {
        self.materialized.get().is_some()
    }

    pub fn try_bytes(&self) -> Result<&[u8], DocsightError> {
        if let Some(slice) = self.source.as_slice() {
            return Ok(slice);
        }
        if let Some(cached) = self.materialized.get() {
            return Ok(cached);
        }
        let path = self
            .source
            .path()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("<document-source>"));
        let loaded = io::read_all_source_bytes(&*self.source)
            .map_err(|source| DocsightError::Io { path, source })?;
        let arc: Arc<[u8]> = Arc::from(loaded);
        let _ = self.materialized.set(arc);
        self.materialized
            .get()
            .map(Arc::as_ref)
            .ok_or_else(|| DocsightError::BackendFailure {
                backend: "io".to_owned(),
                message: "failed to retain materialized document bytes".to_owned(),
            })
    }

    pub fn format(&self) -> DocumentFormat {
        self.format
    }

    pub fn sha256(&self) -> &str {
        &self.digest
    }

    pub fn id(&self) -> String {
        format!("doc_{}", &self.digest[..32])
    }

    pub fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    pub fn object_id(&self, prefix: &str, source_path: &str) -> Result<ObjectId, DocsightError> {
        ObjectId::new(prefix, &self.digest, source_path)
    }
}

pub const MAX_OBJECT_ID_BYTES: usize = 47;
pub const MAX_OBJECT_ID_PREFIX_BYTES: usize = MAX_OBJECT_ID_BYTES - 33;
const LOWER_HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

#[derive(Clone, Copy)]
pub struct ObjectId {
    bytes: [u8; MAX_OBJECT_ID_BYTES],
    len: u8,
}

impl ObjectId {
    pub const EMPTY: Self = Self {
        bytes: [0; MAX_OBJECT_ID_BYTES],
        len: 0,
    };

    pub fn new(
        prefix: &str,
        document_digest: &str,
        source_path: &str,
    ) -> Result<Self, DocsightError> {
        if prefix.is_empty() {
            return Err(DocsightError::InvalidArgument {
                message: "object id prefix must not be empty".to_owned(),
            });
        }
        if prefix.len() > MAX_OBJECT_ID_PREFIX_BYTES {
            return Err(DocsightError::InvalidArgument {
                message: format!(
                    "object id prefix exceeds {MAX_OBJECT_ID_PREFIX_BYTES} bytes: {prefix}"
                ),
            });
        }
        let mut hasher = Sha256::new();
        hasher.update(document_digest.as_bytes());
        hasher.update([0]);
        hasher.update(source_path.as_bytes());
        let digest = hasher.finalize();
        let mut bytes = [0_u8; MAX_OBJECT_ID_BYTES];
        let prefix_bytes = prefix.as_bytes();
        bytes[..prefix_bytes.len()].copy_from_slice(prefix_bytes);
        bytes[prefix_bytes.len()] = b'_';
        let mut cursor = prefix_bytes.len() + 1;
        for &byte in &digest[..16] {
            bytes[cursor] = LOWER_HEX_DIGITS[usize::from(byte >> 4)];
            bytes[cursor + 1] = LOWER_HEX_DIGITS[usize::from(byte & 0x0f)];
            cursor += 2;
        }
        Ok(Self {
            bytes,
            len: cursor as u8,
        })
    }

    pub fn from_raw(raw: impl AsRef<str>) -> Result<Self, DocsightError> {
        let text = raw.as_ref();
        if text.is_empty() {
            return Err(DocsightError::InvalidArgument {
                message: "object id must not be empty".to_owned(),
            });
        }
        if text.len() > MAX_OBJECT_ID_BYTES {
            return Err(DocsightError::InvalidArgument {
                message: format!(
                    "object id exceeds {MAX_OBJECT_ID_BYTES} bytes: {} bytes supplied",
                    text.len()
                ),
            });
        }
        let mut bytes = [0_u8; MAX_OBJECT_ID_BYTES];
        let raw_bytes = text.as_bytes();
        bytes[..raw_bytes.len()].copy_from_slice(raw_bytes);
        Ok(Self {
            bytes,
            len: raw_bytes.len() as u8,
        })
    }

    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..usize::from(self.len))
            .and_then(|slice| std::str::from_utf8(slice).ok())
            .unwrap_or("")
    }
}

impl PartialEq for ObjectId {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for ObjectId {}

impl PartialOrd for ObjectId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ObjectId {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for ObjectId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl Borrow<str> for ObjectId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Debug for ObjectId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("ObjectId")
            .field(&self.as_str())
            .finish()
    }
}

impl Display for ObjectId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for ObjectId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ObjectId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectIdVisitor;

        impl Visitor<'_> for ObjectIdVisitor {
            type Value = ObjectId;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an object identifier string")
            }

            fn visit_str<E: DeError>(self, value: &str) -> Result<Self::Value, E> {
                ObjectId::from_raw(value).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(ObjectIdVisitor)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Rect {
    pub fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Result<Self, DocsightError> {
        if !x0.is_finite() || !y0.is_finite() || !x1.is_finite() || !y1.is_finite() {
            return Err(DocsightError::InvalidArgument {
                message: "rectangle coordinates must be finite".to_owned(),
            });
        }
        if x0 >= x1 || y0 >= y1 {
            return Err(DocsightError::InvalidArgument {
                message: "rectangle must have positive width and height".to_owned(),
            });
        }
        Ok(Self { x0, y0, x1, y1 })
    }

    pub fn width(self) -> f32 {
        self.x1 - self.x0
    }

    pub fn height(self) -> f32 {
        self.y1 - self.y0
    }

    pub fn intersection(self, other: Self) -> Option<Self> {
        let x0 = self.x0.max(other.x0);
        let y0 = self.y0.max(other.y0);
        let x1 = self.x1.min(other.x1);
        let y1 = self.y1.min(other.y1);
        if x0 < x1 && y0 < y1 {
            Some(Self { x0, y0, x1, y1 })
        } else {
            None
        }
    }

    pub fn contains_point(self, x: f32, y: f32) -> bool {
        x >= self.x0 && x <= self.x1 && y >= self.y0 && y <= self.y1
    }

    pub fn intersects(self, other: Self) -> bool {
        self.intersection(other).is_some()
    }
}

/// Leading bytes a PDF header may follow. Readers accept a header within the first 1024 bytes;
/// DocSight accepts it only after whitespace or NUL bytes.
pub const MAX_PDF_HEADER_OFFSET: usize = 1024;

/// Offset of the `%PDF-` header, which may follow only whitespace or NUL bytes within the first
/// [`MAX_PDF_HEADER_OFFSET`] bytes. Offsets inside the PDF are relative to this header.
pub fn pdf_header_offset(bytes: &[u8]) -> Option<usize> {
    let offset = bytes
        .iter()
        .take(MAX_PDF_HEADER_OFFSET + 1)
        .position(|byte| !matches!(byte, b'\0' | b'\t' | b'\n' | b'\x0c' | b'\r' | b' '))?;
    bytes[offset..].starts_with(b"%PDF-").then_some(offset)
}

const ZIP_EOCD_FIXED_BYTES: usize = 22;
const ZIP_MAX_COMMENT_BYTES: usize = 65_535;
const ZIP_EOCD_SEARCH_BYTES: usize = ZIP_EOCD_FIXED_BYTES + ZIP_MAX_COMMENT_BYTES;
const ZIP64_LOCATOR_BYTES: u64 = 20;
const ZIP64_EOCD_MIN_BYTES: usize = 56;
const ZIP_CD_HEADER_BYTES: usize = 46;
const ZIP_CONTENT_TYPES_NAME: &[u8] = b"[Content_Types].xml";
const ZIP_WORD_DOCUMENT_NAME: &[u8] = b"word/document.xml";

const OLE2_MAGIC: &[u8; 8] = &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
const OLE2_HEADER_BYTES: usize = 512;
const OLE2_DIR_ENTRY_BYTES: usize = 128;
const OLE2_MAX_REG_SECTOR: u32 = 0xFFFF_FFFA;
const OLE2_HEADER_DIFAT_COUNT: usize = 109;
const OLE2_HEADER_DIFAT_OFFSET: usize = 76;
const OLE2_STREAM_OBJECT: u8 = 2;

const ENCRYPTED_PACKAGE_UTF16LE: &[u8] = &[
    b'E', 0, b'n', 0, b'c', 0, b'r', 0, b'y', 0, b'p', 0, b't', 0, b'e', 0, b'd', 0, b'P', 0, b'a',
    0, b'c', 0, b'k', 0, b'a', 0, b'g', 0, b'e', 0,
];

pub fn sniff_format_from_source(source: &dyn ByteSource) -> Result<DocumentFormat, DocsightError> {
    let total_len = source.len();
    let probe_len = usize::try_from(total_len.min((MAX_PDF_HEADER_OFFSET + 5) as u64)).unwrap_or(0);
    if probe_len > 0 {
        let mut head = [0_u8; MAX_PDF_HEADER_OFFSET + 5];
        let head_slice = &mut head[..probe_len];
        source
            .read_exact_at(0, head_slice)
            .map_err(|error| source_io_error(source, error))?;
        if pdf_header_offset(head_slice).is_some() {
            return Ok(DocumentFormat::Pdf);
        }
        if head_slice.starts_with(b"PK\x03\x04")
            || head_slice.starts_with(b"PK\x05\x06")
            || head_slice.starts_with(b"PK\x07\x08")
        {
            if sniff_zip_is_docx(source)? {
                return Ok(DocumentFormat::Docx);
            }
            return Err(DocsightError::UnsupportedFormat);
        }
        if head_slice.starts_with(OLE2_MAGIC) {
            if sniff_ole2_encrypted_package(source)? {
                return Err(DocsightError::EncryptedPackage);
            }
            return Err(DocsightError::UnsupportedFormat);
        }
    }
    Err(DocsightError::UnsupportedFormat)
}

fn source_io_error(source: &dyn ByteSource, error: std::io::Error) -> DocsightError {
    DocsightError::Io {
        path: source
            .path()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("<document-source>")),
        source: error,
    }
}

fn read_exact_or_eof(
    source: &dyn ByteSource,
    offset: u64,
    out: &mut [u8],
) -> Result<bool, DocsightError> {
    match source.read_exact_at(offset, out) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(source_io_error(source, error)),
    }
}

struct BoundedRangeReader<'a> {
    source: &'a dyn ByteSource,
    position: u64,
    end: u64,
    buf: Vec<u8>,
    buf_start: u64,
    cursor: usize,
    filled: usize,
}

impl<'a> BoundedRangeReader<'a> {
    fn new(source: &'a dyn ByteSource, start: u64, end: u64) -> Self {
        Self {
            source,
            position: start,
            end,
            buf: vec![0_u8; DEFAULT_IO_WINDOW_BYTES],
            buf_start: start,
            cursor: 0,
            filled: 0,
        }
    }

    fn remaining(&self) -> u64 {
        self.end.saturating_sub(self.position)
    }

    fn read_exact(&mut self, out: &mut [u8]) -> Result<bool, DocsightError> {
        let Ok(need) = u64::try_from(out.len()) else {
            return Ok(false);
        };
        if need > self.remaining() {
            return Ok(false);
        }
        let mut written = 0_usize;
        while written < out.len() {
            if self.cursor >= self.filled && !self.refill()? {
                return Ok(false);
            }
            let take = (self.filled - self.cursor).min(out.len() - written);
            out[written..written + take]
                .copy_from_slice(&self.buf[self.cursor..self.cursor + take]);
            self.cursor += take;
            written += take;
            self.position = self.position.saturating_add(take as u64);
        }
        Ok(true)
    }

    fn skip(&mut self, count: u64) -> bool {
        if count > self.remaining() {
            return false;
        }
        let Some(target) = self.position.checked_add(count) else {
            return false;
        };
        let buf_end = self.buf_start.checked_add(self.filled as u64);
        if self.filled > 0 && target >= self.buf_start && buf_end.is_some_and(|end| target < end) {
            let Ok(cursor) = usize::try_from(target - self.buf_start) else {
                return false;
            };
            self.cursor = cursor;
        } else {
            self.buf_start = target;
            self.cursor = 0;
            self.filled = 0;
        }
        self.position = target;
        true
    }

    fn refill(&mut self) -> Result<bool, DocsightError> {
        let rem = self.remaining();
        if rem == 0 {
            return Ok(false);
        }
        let Ok(want) = usize::try_from(rem.min(self.buf.len() as u64)) else {
            return Ok(false);
        };
        self.buf_start = self.position;
        self.cursor = 0;
        self.filled = 0;
        loop {
            match self.source.read_at(self.position, &mut self.buf[..want]) {
                Ok(0) => return Ok(false),
                Ok(read) => {
                    self.filled = read;
                    return Ok(true);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(source_io_error(self.source, error)),
            }
        }
    }
}

fn malformed_zip(message: impl Into<String>) -> DocsightError {
    DocsightError::MalformedDocument {
        message: message.into(),
    }
}

fn sniff_zip_is_docx(source: &dyn ByteSource) -> Result<bool, DocsightError> {
    let total_len = source.len();
    if total_len < ZIP_EOCD_FIXED_BYTES as u64 {
        return Ok(false);
    }
    let tail_len = usize::try_from(total_len.min(ZIP_EOCD_SEARCH_BYTES as u64)).unwrap_or(0);
    let tail_start = total_len - tail_len as u64;
    let mut tail = vec![0_u8; tail_len];
    if !read_exact_or_eof(source, tail_start, &mut tail)? {
        return Ok(false);
    }
    let Some(eocd_rel) = find_zip_eocd(&tail) else {
        return Ok(false);
    };
    let eocd = &tail[eocd_rel..];
    let eocd_offset = tail_start.saturating_add(eocd_rel as u64);
    let disk_no = u16::from_le_bytes([eocd[4], eocd[5]]);
    let cd_disk = u16::from_le_bytes([eocd[6], eocd[7]]);
    let entries_on_disk = u16::from_le_bytes([eocd[8], eocd[9]]);
    let mut total_entries = u64::from(u16::from_le_bytes([eocd[10], eocd[11]]));
    let mut cd_size = u64::from(u32::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15]]));
    let mut cd_offset = u64::from(u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]));
    let needs_zip64 = disk_no == u16::MAX
        || cd_disk == u16::MAX
        || entries_on_disk == u16::MAX
        || total_entries == u64::from(u16::MAX)
        || cd_size == u64::from(u32::MAX)
        || cd_offset == u64::from(u32::MAX);
    let mut cd_upper_bound = eocd_offset;
    if let Some(locator_offset) = eocd_offset.checked_sub(ZIP64_LOCATOR_BYTES) {
        let mut locator = [0_u8; 20];
        if read_exact_or_eof(source, locator_offset, &mut locator)?
            && locator.starts_with(b"PK\x06\x07")
        {
            let zip64_eocd_offset = read_u64_le(&locator, 8);
            if zip64_eocd_offset
                .checked_add(ZIP64_EOCD_MIN_BYTES as u64)
                .is_none_or(|end| end > locator_offset)
            {
                return sniff_zip_local_headers_or_err(
                    source,
                    "ZIP64 end of central directory record is truncated",
                );
            }
            let mut z64 = [0_u8; ZIP64_EOCD_MIN_BYTES];
            if !read_exact_or_eof(source, zip64_eocd_offset, &mut z64)?
                || !z64.starts_with(b"PK\x06\x06")
            {
                return sniff_zip_local_headers_or_err(
                    source,
                    "ZIP64 end of central directory signature is invalid",
                );
            }
            total_entries = read_u64_le(&z64, 32);
            cd_size = read_u64_le(&z64, 40);
            cd_offset = read_u64_le(&z64, 48);
            cd_upper_bound = zip64_eocd_offset;
        } else if needs_zip64 {
            return sniff_zip_local_headers_or_err(source, "ZIP64 locator is missing");
        }
    } else if needs_zip64 {
        return sniff_zip_local_headers_or_err(source, "ZIP64 locator is truncated");
    }
    let cd_end = match cd_offset.checked_add(cd_size) {
        Some(end) => end,
        None => {
            return sniff_zip_local_headers_or_err(
                source,
                "ZIP central directory range overflows u64",
            );
        }
    };
    if cd_end > cd_upper_bound {
        return sniff_zip_local_headers_or_err(
            source,
            "ZIP central directory exceeds archive bounds",
        );
    }
    let mut reader = BoundedRangeReader::new(source, cd_offset, cd_end);
    let mut header = [0_u8; ZIP_CD_HEADER_BYTES];
    let mut name_buf = [0_u8; ZIP_CONTENT_TYPES_NAME.len()];
    let mut has_content_types = false;
    let mut has_word_document = false;
    let mut seen = 0_u64;
    while reader.remaining() > 0 && seen < total_entries {
        if !reader.read_exact(&mut header)? || !header.starts_with(b"PK\x01\x02") {
            return sniff_zip_local_headers_or_err(
                source,
                "ZIP central directory header is invalid",
            );
        }
        let name_len = u64::from(u16::from_le_bytes([header[28], header[29]]));
        let extra_len = u64::from(u16::from_le_bytes([header[30], header[31]]));
        let comment_len = u64::from(u16::from_le_bytes([header[32], header[33]]));
        if name_len == ZIP_CONTENT_TYPES_NAME.len() as u64 {
            if !reader.read_exact(&mut name_buf[..ZIP_CONTENT_TYPES_NAME.len()])? {
                return sniff_zip_local_headers_or_err(
                    source,
                    "ZIP central directory entry name is truncated",
                );
            }
            if &name_buf[..ZIP_CONTENT_TYPES_NAME.len()] == ZIP_CONTENT_TYPES_NAME {
                has_content_types = true;
            }
        } else if name_len == ZIP_WORD_DOCUMENT_NAME.len() as u64 {
            if !reader.read_exact(&mut name_buf[..ZIP_WORD_DOCUMENT_NAME.len()])? {
                return sniff_zip_local_headers_or_err(
                    source,
                    "ZIP central directory entry name is truncated",
                );
            }
            if &name_buf[..ZIP_WORD_DOCUMENT_NAME.len()] == ZIP_WORD_DOCUMENT_NAME {
                has_word_document = true;
            }
        } else if !reader.skip(name_len) {
            return sniff_zip_local_headers_or_err(
                source,
                "ZIP central directory entry name exceeds bounds",
            );
        }
        if has_content_types && has_word_document {
            return Ok(true);
        }
        let trailing = match extra_len.checked_add(comment_len) {
            Some(total) => total,
            None => {
                return sniff_zip_local_headers_or_err(
                    source,
                    "ZIP central directory field length overflowed",
                );
            }
        };
        if !reader.skip(trailing) {
            return sniff_zip_local_headers_or_err(
                source,
                "ZIP central directory entry exceeds bounds",
            );
        }
        seen = seen.saturating_add(1);
    }
    Ok(false)
}

fn sniff_zip_local_headers_or_err(
    source: &dyn ByteSource,
    message: &str,
) -> Result<bool, DocsightError> {
    if sniff_zip_local_headers(source)? {
        Ok(true)
    } else {
        Err(malformed_zip(message))
    }
}

fn sniff_zip_local_headers(source: &dyn ByteSource) -> Result<bool, DocsightError> {
    let total_len = source.len();
    let mut offset = 0_u64;
    let mut header = [0_u8; 30];
    let mut name_buf = [0_u8; ZIP_CONTENT_TYPES_NAME.len()];
    let mut has_content_types = false;
    let mut has_word_document = false;
    while offset.checked_add(30).is_some_and(|end| end <= total_len) {
        if !read_exact_or_eof(source, offset, &mut header)? || !header.starts_with(b"PK\x03\x04") {
            break;
        }
        let flags = u16::from_le_bytes([header[6], header[7]]);
        let mut comp_size = u64::from(u32::from_le_bytes([
            header[18], header[19], header[20], header[21],
        ]));
        let uncomp_size = u64::from(u32::from_le_bytes([
            header[22], header[23], header[24], header[25],
        ]));
        let name_len = u64::from(u16::from_le_bytes([header[26], header[27]]));
        let extra_len = u64::from(u16::from_le_bytes([header[28], header[29]]));
        let Some(name_offset) = offset.checked_add(30) else {
            break;
        };
        let Some(extra_offset) = name_offset.checked_add(name_len) else {
            break;
        };
        let Some(data_offset) = extra_offset.checked_add(extra_len) else {
            break;
        };
        if data_offset > total_len {
            break;
        }
        if name_len == ZIP_CONTENT_TYPES_NAME.len() as u64 {
            if !read_exact_or_eof(source, name_offset, &mut name_buf)? {
                break;
            }
            if name_buf.as_slice() == ZIP_CONTENT_TYPES_NAME {
                has_content_types = true;
            }
        } else if name_len == ZIP_WORD_DOCUMENT_NAME.len() as u64 {
            if !read_exact_or_eof(
                source,
                name_offset,
                &mut name_buf[..ZIP_WORD_DOCUMENT_NAME.len()],
            )? {
                break;
            }
            if &name_buf[..ZIP_WORD_DOCUMENT_NAME.len()] == ZIP_WORD_DOCUMENT_NAME {
                has_word_document = true;
            }
        }
        if has_content_types && has_word_document {
            return Ok(true);
        }
        if flags & 0x08 != 0 {
            break;
        }
        if comp_size == u64::from(u32::MAX) {
            let Some(resolved) =
                read_zip64_extra_compressed_size(source, extra_offset, extra_len, uncomp_size)?
            else {
                break;
            };
            comp_size = resolved;
        }
        let Some(next_offset) = data_offset.checked_add(comp_size) else {
            break;
        };
        if next_offset <= offset || next_offset > total_len {
            break;
        }
        offset = next_offset;
    }
    Ok(false)
}

fn read_zip64_extra_compressed_size(
    source: &dyn ByteSource,
    extra_offset: u64,
    extra_len: u64,
    header_uncomp_size: u64,
) -> Result<Option<u64>, DocsightError> {
    let Ok(len) = usize::try_from(extra_len) else {
        return Ok(None);
    };
    let mut extra = vec![0_u8; len];
    if !read_exact_or_eof(source, extra_offset, &mut extra)? {
        return Ok(None);
    }
    let mut cursor = 0_usize;
    while cursor.checked_add(4).is_some_and(|end| end <= extra.len()) {
        let id = u16::from_le_bytes([extra[cursor], extra[cursor + 1]]);
        let field_len = usize::from(u16::from_le_bytes([extra[cursor + 2], extra[cursor + 3]]));
        let Some(body_start) = cursor.checked_add(4) else {
            return Ok(None);
        };
        let Some(body_end) = body_start.checked_add(field_len) else {
            return Ok(None);
        };
        if body_end > extra.len() {
            return Ok(None);
        }
        if id == 0x0001 {
            let body = &extra[body_start..body_end];
            let need_uncomp = header_uncomp_size == u64::from(u32::MAX);
            let comp_pos = if need_uncomp { 8_usize } else { 0_usize };
            if body.len() >= comp_pos + 8 {
                return Ok(Some(read_u64_le(body, comp_pos)));
            }
            return Ok(None);
        }
        cursor = body_end;
    }
    Ok(None)
}

fn find_zip_eocd(tail: &[u8]) -> Option<usize> {
    if tail.len() < ZIP_EOCD_FIXED_BYTES {
        return None;
    }
    let mut pos = tail.len() - ZIP_EOCD_FIXED_BYTES;
    loop {
        if tail[pos..].starts_with(b"PK\x05\x06") {
            let comment_len = usize::from(u16::from_le_bytes([tail[pos + 20], tail[pos + 21]]));
            if pos.checked_add(ZIP_EOCD_FIXED_BYTES + comment_len) == Some(tail.len()) {
                return Some(pos);
            }
        }
        if pos == 0 {
            return None;
        }
        pos -= 1;
    }
}

fn read_u64_le(bytes: &[u8], offset: usize) -> u64 {
    let mut word = [0_u8; 8];
    if let Some(slice) = bytes.get(offset..offset + 8) {
        word.copy_from_slice(slice);
    }
    u64::from_le_bytes(word)
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    let word: [u8; 4] = slice.try_into().ok()?;
    Some(u32::from_le_bytes(word))
}

fn ole2_sector_offset(sector_id: u32, sector_size: u64, total_len: u64) -> Option<u64> {
    if sector_id > OLE2_MAX_REG_SECTOR {
        return None;
    }
    let offset = u64::from(sector_id)
        .checked_add(1)?
        .checked_mul(sector_size)?;
    offset
        .checked_add(sector_size)
        .filter(|end| *end <= total_len)?;
    Some(offset)
}

fn resolve_ole2_fat_sector(
    source: &dyn ByteSource,
    header: &[u8; OLE2_HEADER_BYTES],
    sector_size: usize,
    fat_index: u32,
    difat_buf: &mut [u8],
) -> Result<Option<u32>, DocsightError> {
    let Ok(idx) = usize::try_from(fat_index) else {
        return Ok(None);
    };
    if idx < OLE2_HEADER_DIFAT_COUNT {
        return Ok(read_u32_le(header, OLE2_HEADER_DIFAT_OFFSET + idx * 4)
            .filter(|id| *id <= OLE2_MAX_REG_SECTOR));
    }
    let Some(entries_per_difat) = (sector_size / 4).checked_sub(1) else {
        return Ok(None);
    };
    if entries_per_difat == 0 {
        return Ok(None);
    }
    let remaining = idx - OLE2_HEADER_DIFAT_COUNT;
    let chain_step = remaining / entries_per_difat;
    let entry_slot = remaining % entries_per_difat;
    let Some(mut current_difat) = read_u32_le(header, 68) else {
        return Ok(None);
    };
    let Some(num_difat_sectors) = read_u32_le(header, 72) else {
        return Ok(None);
    };
    let Ok(limit_steps) = usize::try_from(num_difat_sectors) else {
        return Ok(None);
    };
    if chain_step >= limit_steps {
        return Ok(None);
    }
    let mut visited = FxHashSet::default();
    let total_len = source.len();
    for step in 0..=chain_step {
        if current_difat > OLE2_MAX_REG_SECTOR || !visited.insert(current_difat) {
            return Ok(None);
        }
        let Some(offset) = ole2_sector_offset(current_difat, sector_size as u64, total_len) else {
            return Ok(None);
        };
        if !read_exact_or_eof(source, offset, difat_buf)? {
            return Ok(None);
        }
        if step == chain_step {
            return Ok(
                read_u32_le(difat_buf, entry_slot * 4).filter(|id| *id <= OLE2_MAX_REG_SECTOR)
            );
        }
        let Some(next_difat) = read_u32_le(difat_buf, entries_per_difat * 4) else {
            return Ok(None);
        };
        current_difat = next_difat;
    }
    Ok(None)
}

fn sniff_ole2_encrypted_package(source: &dyn ByteSource) -> Result<bool, DocsightError> {
    let total_len = source.len();
    if total_len < OLE2_HEADER_BYTES as u64 {
        return Ok(false);
    }
    let mut header = [0_u8; OLE2_HEADER_BYTES];
    if !read_exact_or_eof(source, 0, &mut header)? || !header.starts_with(OLE2_MAGIC) {
        return Ok(false);
    }
    if u16::from_le_bytes([header[28], header[29]]) != 0xFFFE {
        return Ok(false);
    }
    let sector_shift = u16::from_le_bytes([header[30], header[31]]);
    let sector_size = match sector_shift {
        9 => 512_usize,
        12 => 4096_usize,
        _ => return Ok(false),
    };
    let Some(first_dir_sector) = read_u32_le(&header, 48) else {
        return Ok(false);
    };
    let entries_per_fat = (sector_size / 4) as u32;
    let mut dir_buf = vec![0_u8; sector_size];
    let mut fat_buf = vec![0_u8; sector_size];
    let mut difat_buf = vec![0_u8; sector_size];
    let mut cached_fat_sector: Option<u32> = None;
    let mut visited_dir = FxHashSet::default();
    let mut current_dir = first_dir_sector;
    while current_dir <= OLE2_MAX_REG_SECTOR && visited_dir.insert(current_dir) {
        let Some(dir_offset) = ole2_sector_offset(current_dir, sector_size as u64, total_len)
        else {
            return Ok(false);
        };
        if !read_exact_or_eof(source, dir_offset, &mut dir_buf)? {
            return Ok(false);
        }
        for entry in dir_buf.chunks_exact(OLE2_DIR_ENTRY_BYTES) {
            if entry[66] != OLE2_STREAM_OBJECT {
                continue;
            }
            let name_len = usize::from(u16::from_le_bytes([entry[64], entry[65]]));
            if !(2..=64).contains(&name_len) || name_len % 2 != 0 {
                continue;
            }
            let raw_name = &entry[..name_len];
            let trimmed = raw_name.strip_suffix(&[0, 0]).unwrap_or(raw_name);
            if trimmed == ENCRYPTED_PACKAGE_UTF16LE {
                return Ok(true);
            }
        }
        let fat_index = current_dir / entries_per_fat;
        let fat_slot = (current_dir % entries_per_fat) as usize;
        let Some(fat_sector_id) =
            resolve_ole2_fat_sector(source, &header, sector_size, fat_index, &mut difat_buf)?
        else {
            return Ok(false);
        };
        if cached_fat_sector != Some(fat_sector_id) {
            let Some(fat_offset) = ole2_sector_offset(fat_sector_id, sector_size as u64, total_len)
            else {
                return Ok(false);
            };
            if !read_exact_or_eof(source, fat_offset, &mut fat_buf)? {
                return Ok(false);
            }
            cached_fat_sector = Some(fat_sector_id);
        }
        let Some(next_dir) = read_u32_le(&fat_buf, fat_slot * 4) else {
            return Ok(false);
        };
        current_dir = next_dir;
    }
    Ok(false)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    io::encode_lower_hex(&digest)
}

#[cfg(test)]
mod tests {
    use super::{
        DocsightError, DocumentFormat, DocumentSource, ERROR_CATALOG, ErrorLocation, Rect,
    };
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    fn build_minimal_zip(entries: &[(&str, u64)], zip64: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut records = Vec::new();
        for &(name, offset) in entries {
            if out.is_empty() {
                out.extend_from_slice(b"PK\x03\x04");
                out.extend_from_slice(&[0_u8; 26]);
            }
            if offset > out.len() as u64 {
                out.resize(offset as usize, 0);
            }
            records.push((name.as_bytes(), out.len() as u64));
        }
        let cd_offset = out.len() as u64;
        for (name, _) in &records {
            out.extend_from_slice(b"PK\x01\x02");
            out.extend_from_slice(&[0_u8; 24]);
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&[0_u8; 12]);
            out.extend_from_slice(name);
        }
        let cd_size = out.len() as u64 - cd_offset;
        if zip64 {
            let z64_offset = out.len() as u64;
            out.extend_from_slice(b"PK\x06\x06");
            out.extend_from_slice(&44_u64.to_le_bytes());
            out.extend_from_slice(&45_u16.to_le_bytes());
            out.extend_from_slice(&45_u16.to_le_bytes());
            out.extend_from_slice(&0_u32.to_le_bytes());
            out.extend_from_slice(&0_u32.to_le_bytes());
            out.extend_from_slice(&(records.len() as u64).to_le_bytes());
            out.extend_from_slice(&(records.len() as u64).to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());

            out.extend_from_slice(b"PK\x06\x07");
            out.extend_from_slice(&0_u32.to_le_bytes());
            out.extend_from_slice(&z64_offset.to_le_bytes());
            out.extend_from_slice(&1_u32.to_le_bytes());

            out.extend_from_slice(b"PK\x05\x06");
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&u16::MAX.to_le_bytes());
            out.extend_from_slice(&u16::MAX.to_le_bytes());
            out.extend_from_slice(&u32::MAX.to_le_bytes());
            out.extend_from_slice(&u32::MAX.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
        } else {
            out.extend_from_slice(b"PK\x05\x06");
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&(records.len() as u16).to_le_bytes());
            out.extend_from_slice(&(records.len() as u16).to_le_bytes());
            out.extend_from_slice(&(cd_size as u32).to_le_bytes());
            out.extend_from_slice(&(cd_offset as u32).to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
        }
        out
    }

    fn build_minimal_ole2(stream_name: &str) -> Vec<u8> {
        let sector_size = 512_usize;
        let mut bytes = vec![0_u8; sector_size * 3];
        bytes[..8].copy_from_slice(super::OLE2_MAGIC);
        bytes[26..28].copy_from_slice(&3_u16.to_le_bytes());
        bytes[28..30].copy_from_slice(&0xFFFE_u16.to_le_bytes());
        bytes[30..32].copy_from_slice(&9_u16.to_le_bytes());
        bytes[32..34].copy_from_slice(&6_u16.to_le_bytes());
        bytes[44..48].copy_from_slice(&1_u32.to_le_bytes());
        bytes[48..52].copy_from_slice(&1_u32.to_le_bytes());
        bytes[60..64].copy_from_slice(&0xFFFF_FFFE_u32.to_le_bytes());
        bytes[68..72].copy_from_slice(&0xFFFF_FFFE_u32.to_le_bytes());
        bytes[76..80].copy_from_slice(&0_u32.to_le_bytes());
        for idx in 1..super::OLE2_HEADER_DIFAT_COUNT {
            let pos = super::OLE2_HEADER_DIFAT_OFFSET + idx * 4;
            bytes[pos..pos + 4].copy_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
        }
        let fat = &mut bytes[sector_size..sector_size * 2];
        fat[0..4].copy_from_slice(&0xFFFF_FFFD_u32.to_le_bytes());
        fat[4..8].copy_from_slice(&0xFFFF_FFFE_u32.to_le_bytes());
        for idx in 2..(sector_size / 4) {
            fat[idx * 4..idx * 4 + 4].copy_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
        }
        let dir = &mut bytes[sector_size * 2..sector_size * 3];
        let mut name_utf16 = Vec::new();
        for unit in stream_name.encode_utf16().chain(std::iter::once(0)) {
            name_utf16.extend_from_slice(&unit.to_le_bytes());
        }
        dir[..name_utf16.len()].copy_from_slice(&name_utf16);
        dir[64..66].copy_from_slice(&(name_utf16.len() as u16).to_le_bytes());
        dir[66] = super::OLE2_STREAM_OBJECT;
        bytes
    }

    fn docx_signature() -> Vec<u8> {
        build_minimal_zip(
            &[("[Content_Types].xml", 0), ("word/document.xml", 0)],
            false,
        )
    }

    fn variant_name(error: &DocsightError) -> &'static str {
        match error {
            DocsightError::FontUnavailable { .. } => "FontUnavailable",
            DocsightError::InvalidArgument { .. } => "InvalidArgument",
            DocsightError::AccessDenied { .. } => "AccessDenied",
            DocsightError::Io { .. } => "Io",
            DocsightError::UnsupportedFormat => "UnsupportedFormat",
            DocsightError::ResourceLimit { .. } => "ResourceLimit",
            DocsightError::MalformedDocument { .. } => "MalformedDocument",
            DocsightError::MalformedDocumentAt { .. } => "MalformedDocumentAt",
            DocsightError::VerificationFailed { .. } => "VerificationFailed",
            DocsightError::EncryptedDocument => "EncryptedDocument",
            DocsightError::EncryptedPackage => "EncryptedPackage",
            DocsightError::BackendFailure { .. } => "BackendFailure",
            DocsightError::UnsupportedOperation { .. } => "UnsupportedOperation",
            DocsightError::UnsupportedFeature { .. } => "UnsupportedFeature",
            DocsightError::ObjectNotFound { .. } => "ObjectNotFound",
        }
    }

    fn every_error_variant() -> Vec<DocsightError> {
        vec![
            DocsightError::AccessDenied {
                operation: "input path".to_owned(),
            },
            DocsightError::FontUnavailable {
                font: super::FontRequirement {
                    family: "Missing Font".to_owned(),
                    bold: false,
                    italic: false,
                },
                location: None,
            },
            DocsightError::InvalidArgument {
                message: "message".to_owned(),
            },
            DocsightError::Io {
                path: PathBuf::from("document.pdf"),
                source: std::io::Error::from(std::io::ErrorKind::NotFound),
            },
            DocsightError::UnsupportedFormat,
            DocsightError::ResourceLimit {
                resource: "bytes".to_owned(),
                limit: 1,
            },
            DocsightError::MalformedDocument {
                message: "message".to_owned(),
            },
            DocsightError::MalformedDocumentAt {
                message: "message".to_owned(),
                location: ErrorLocation::default(),
            },
            DocsightError::VerificationFailed {
                message: "message".to_owned(),
            },
            DocsightError::EncryptedDocument,
            DocsightError::EncryptedPackage,
            DocsightError::BackendFailure {
                backend: "backend".to_owned(),
                message: "message".to_owned(),
            },
            DocsightError::UnsupportedOperation {
                operation: "render".to_owned(),
                format: DocumentFormat::Docx,
            },
            DocsightError::UnsupportedFeature {
                feature: "feature".to_owned(),
            },
            DocsightError::ObjectNotFound {
                object: "p_0".to_owned(),
            },
        ]
    }

    #[test]
    fn error_catalog_is_complete() {
        let samples = every_error_variant();
        let covered = samples.iter().map(variant_name).collect::<BTreeSet<_>>();
        assert_eq!(
            covered.len(),
            samples.len(),
            "every_error_variant must list each variant exactly once"
        );

        let mut reached = BTreeSet::new();
        let mut missing = Vec::new();
        for error in &samples {
            let diagnostic = error.diagnostic();
            match ERROR_CATALOG
                .iter()
                .find(|entry| entry.code == diagnostic.code)
            {
                Some(entry) => {
                    assert_eq!(
                        entry.exit_code,
                        error.exit_code(),
                        "{} disagrees with ERROR_CATALOG on the exit code for {}",
                        variant_name(error),
                        diagnostic.code
                    );
                    reached.insert(entry.code);
                }
                None => missing.push(format!("{} -> {}", variant_name(error), diagnostic.code)),
            }
        }
        assert!(
            missing.is_empty(),
            "ERROR_CATALOG is missing codes produced by: {}",
            missing.join(", ")
        );

        let listed = ERROR_CATALOG
            .iter()
            .map(|entry| entry.code)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            listed, reached,
            "ERROR_CATALOG lists codes that no DocsightError variant can produce"
        );
    }

    #[test]
    fn finds_a_pdf_header_only_after_whitespace_within_the_first_kilobyte() {
        use super::{MAX_PDF_HEADER_OFFSET, pdf_header_offset};
        assert_eq!(pdf_header_offset(b"%PDF-1.7\n"), Some(0));
        assert_eq!(pdf_header_offset(b"\n\0 \t\r\x0c%PDF-1.7\n"), Some(6));
        let mut padded = vec![b' '; MAX_PDF_HEADER_OFFSET];
        padded.extend_from_slice(b"%PDF-1.7\n");
        assert_eq!(pdf_header_offset(&padded), Some(MAX_PDF_HEADER_OFFSET));
        padded.insert(0, b' ');
        assert_eq!(pdf_header_offset(&padded), None);
        assert_eq!(pdf_header_offset(b"x%PDF-1.7\n"), None);
        assert_eq!(pdf_header_offset(b"<html>%PDF-1.7\n"), None);
        assert_eq!(pdf_header_offset(b"   "), None);
        assert_eq!(pdf_header_offset(b""), None);
    }

    #[test]
    fn identifies_pdf_by_magic_bytes() -> Result<(), DocsightError> {
        let prefixed = DocumentSource::from_bytes(b"\r\n%PDF-1.7\n".to_vec())?;
        assert_eq!(prefixed.format(), DocumentFormat::Pdf);
        assert!(matches!(
            DocumentSource::from_bytes(b"junk%PDF-1.7\n".to_vec()),
            Err(DocsightError::UnsupportedFormat)
        ));
        let source = DocumentSource::from_bytes(b"%PDF-1.7\n".to_vec())?;
        assert_eq!(source.format(), DocumentFormat::Pdf);
        Ok(())
    }

    #[test]
    fn identifies_docx_by_package_markers() -> Result<(), DocsightError> {
        let source = DocumentSource::from_bytes(docx_signature())?;
        assert_eq!(source.format(), DocumentFormat::Docx);
        Ok(())
    }

    #[test]
    fn sniffs_zip_central_directory_zip64_and_ole2_directory() -> Result<(), DocsightError> {
        let zip64 = build_minimal_zip(
            &[("[Content_Types].xml", 0), ("word/document.xml", 0)],
            true,
        );
        let source = DocumentSource::from_bytes(zip64)?;
        assert_eq!(source.format(), DocumentFormat::Docx);

        let missing_main_part = build_minimal_zip(&[("[Content_Types].xml", 0)], true);
        assert!(matches!(
            DocumentSource::from_bytes(missing_main_part),
            Err(DocsightError::UnsupportedFormat)
        ));

        let mut interior_only = b"PK\x03\x04".to_vec();
        interior_only.resize(150 * 1024, b'x');
        interior_only.extend_from_slice(b"[Content_Types].xml");
        interior_only.extend_from_slice(b"word/document.xml");
        interior_only.resize(300 * 1024, b'x');
        assert!(matches!(
            DocumentSource::from_bytes(interior_only),
            Err(DocsightError::UnsupportedFormat)
        ));

        let ole2_encrypted = build_minimal_ole2("EncryptedPackage");
        assert!(matches!(
            DocumentSource::from_bytes(ole2_encrypted),
            Err(DocsightError::EncryptedPackage)
        ));

        let ole2_plain = build_minimal_ole2("WordDocument");
        assert!(matches!(
            DocumentSource::from_bytes(ole2_plain),
            Err(DocsightError::UnsupportedFormat)
        ));
        Ok(())
    }

    #[test]
    fn streams_large_docx_past_sixty_four_mib_without_materializing()
    -> Result<(), Box<dyn std::error::Error>> {
        use sha2::{Digest, Sha256};
        use std::io::{Seek, SeekFrom, Write};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("large.docx");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        file.write_all(b"PK\x03\x04")?;
        let cd_offset = 72 * 1024 * 1024_u64;
        file.set_len(cd_offset)?;
        file.seek(SeekFrom::Start(cd_offset))?;

        let names: [&[u8]; 2] = [b"[Content_Types].xml", b"word/document.xml"];
        let mut cd = Vec::new();
        for name in names {
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&[0_u8; 24]);
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&[0_u8; 12]);
            cd.extend_from_slice(name);
        }
        let cd_size = cd.len() as u32;
        file.write_all(&cd)?;
        file.write_all(b"PK\x05\x06")?;
        file.write_all(&0_u16.to_le_bytes())?;
        file.write_all(&0_u16.to_le_bytes())?;
        file.write_all(&(names.len() as u16).to_le_bytes())?;
        file.write_all(&(names.len() as u16).to_le_bytes())?;
        file.write_all(&cd_size.to_le_bytes())?;
        file.write_all(&(cd_offset as u32).to_le_bytes())?;
        file.write_all(&0_u16.to_le_bytes())?;
        file.flush()?;
        drop(file);

        assert!(matches!(
            DocumentSource::open_with_optional_limit(&path, Some(super::MAX_INSPECT_BYTES)),
            Err(DocsightError::ResourceLimit { .. })
        ));

        let opened = DocumentSource::open(&path)?;
        assert_eq!(opened.format(), DocumentFormat::Docx);
        assert!(opened.size_bytes() > super::MAX_INSPECT_BYTES);
        assert!(opened.materialized.get().is_none());

        let streamed = DocumentSource::open_streaming(&path)?;
        assert_eq!(streamed.format(), DocumentFormat::Docx);
        assert!(streamed.size_bytes() > super::MAX_INSPECT_BYTES);
        assert!(streamed.materialized.get().is_none());

        let mut reader = std::fs::File::open(&path)?;
        let mut hasher = Sha256::new();
        let mut chunk = vec![0_u8; 64 * 1024];
        loop {
            let read = std::io::Read::read(&mut reader, &mut chunk)?;
            if read == 0 {
                break;
            }
            hasher.update(&chunk[..read]);
        }
        let expected = super::io::encode_lower_hex(&hasher.finalize());
        assert_eq!(streamed.sha256(), expected);
        assert!(streamed.materialized.get().is_none());
        Ok(())
    }

    #[test]
    fn streams_pdf_and_materializes_bytes_only_on_demand() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sample.pdf");
        let content = b"%PDF-1.7\n1 0 obj <<>> endobj\n%%EOF\n";
        std::fs::write(&path, content)?;

        let streamed = DocumentSource::open_streaming(&path)?;
        assert_eq!(streamed.format(), DocumentFormat::Pdf);
        assert_eq!(streamed.size_bytes(), content.len() as u64);
        assert!(streamed.materialized.get().is_none());
        assert_eq!(streamed.try_bytes()?, content);
        assert!(streamed.materialized.get().is_some());
        Ok(())
    }

    #[test]
    fn sniffer_propagates_io_errors_retries_interrupted_and_rejects_corrupt_zip64()
    -> Result<(), DocsightError> {
        use std::io;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FaultySource {
            inner: Vec<u8>,
            fail_after_head: bool,
            interrupted_once: AtomicBool,
        }

        impl super::ByteSource for FaultySource {
            fn len(&self) -> u64 {
                self.inner.len() as u64
            }

            fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
                if self.fail_after_head && offset > 0 {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"));
                }
                if !self.fail_after_head
                    && offset > 0
                    && !self.interrupted_once.swap(true, Ordering::AcqRel)
                {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                let start = usize::try_from(offset).unwrap_or(self.inner.len());
                let slice = self.inner.get(start..).unwrap_or(&[]);
                let n = slice.len().min(buf.len());
                buf[..n].copy_from_slice(&slice[..n]);
                Ok(n)
            }
        }

        let valid_zip = docx_signature();
        let io_fault = FaultySource {
            inner: valid_zip.clone(),
            fail_after_head: true,
            interrupted_once: AtomicBool::new(false),
        };
        assert!(matches!(
            super::sniff_format_from_source(&io_fault),
            Err(DocsightError::Io { .. })
        ));

        let retried = FaultySource {
            inner: valid_zip,
            fail_after_head: false,
            interrupted_once: AtomicBool::new(false),
        };
        assert_eq!(
            super::sniff_format_from_source(&retried)?,
            DocumentFormat::Docx
        );

        let mut truncated_z64 = b"PK\x03\x04".to_vec();
        truncated_z64.extend_from_slice(&[0_u8; 26]);
        let z64_offset = truncated_z64.len() as u64;
        truncated_z64.extend_from_slice(b"PK\x06\x06");
        truncated_z64.extend_from_slice(&[0_u8; 16]);
        truncated_z64.extend_from_slice(b"PK\x06\x07");
        truncated_z64.extend_from_slice(&0_u32.to_le_bytes());
        truncated_z64.extend_from_slice(&z64_offset.to_le_bytes());
        truncated_z64.extend_from_slice(&1_u32.to_le_bytes());
        truncated_z64.extend_from_slice(b"PK\x05\x06");
        truncated_z64.extend_from_slice(&u16::MAX.to_le_bytes());
        truncated_z64.extend_from_slice(&u16::MAX.to_le_bytes());
        truncated_z64.extend_from_slice(&u16::MAX.to_le_bytes());
        truncated_z64.extend_from_slice(&u16::MAX.to_le_bytes());
        truncated_z64.extend_from_slice(&u32::MAX.to_le_bytes());
        truncated_z64.extend_from_slice(&u32::MAX.to_le_bytes());
        truncated_z64.extend_from_slice(&0_u16.to_le_bytes());
        assert!(matches!(
            DocumentSource::from_bytes(truncated_z64),
            Err(DocsightError::MalformedDocument { .. })
        ));
        Ok(())
    }

    #[test]
    fn rejects_extension_like_content_without_magic_bytes() {
        let error = DocumentSource::from_bytes(b"report.docx".to_vec());
        assert!(matches!(error, Err(DocsightError::UnsupportedFormat)));
    }

    #[test]
    fn identifies_encrypted_ooxml_package_inside_ole2_container() {
        let bytes = build_minimal_ole2("EncryptedPackage");
        let error = DocumentSource::from_bytes(bytes);
        match error {
            Err(error @ DocsightError::EncryptedPackage) => assert_eq!(error.exit_code(), 12),
            _ => unreachable!("expected EncryptedPackage"),
        }
    }

    #[test]
    fn rejects_legacy_ole2_documents_as_unsupported_format() {
        let bytes = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0x00, 0x01];
        let error = DocumentSource::from_bytes(bytes);
        match error {
            Err(error @ DocsightError::UnsupportedFormat) => assert_eq!(error.exit_code(), 10),
            _ => unreachable!("expected UnsupportedFormat"),
        }
    }

    #[test]
    fn maps_exit_twenty_to_layout_partial_code() {
        let diagnostic = DocsightError::UnsupportedFeature {
            feature: "FlateDecode".to_owned(),
        }
        .diagnostic();
        assert_eq!(diagnostic.code, "LAYOUT_PARTIAL");
        assert_eq!(
            DocsightError::UnsupportedFeature {
                feature: "FlateDecode".to_owned()
            }
            .exit_code(),
            20
        );
    }

    #[test]
    fn maps_encrypted_package_to_encrypted_code() {
        let diagnostic = DocsightError::EncryptedPackage.diagnostic();
        assert_eq!(diagnostic.code, "ENCRYPTED");
        assert_eq!(DocsightError::EncryptedPackage.exit_code(), 12);
    }

    #[test]
    fn creates_stable_identity_from_content() -> Result<(), DocsightError> {
        let first = DocumentSource::from_bytes(b"%PDF-1.7\nstable".to_vec())?;
        let second = DocumentSource::from_bytes(b"%PDF-1.7\nstable".to_vec())?;
        assert_eq!(first.id(), second.id());
        assert_eq!(first.sha256(), second.sha256());
        assert_eq!(first.id().len(), 36);
        assert_eq!(first.object_id("p", "page[1]")?.as_str().len(), 34);
        Ok(())
    }

    #[test]
    fn object_id_is_copy_ordered_hashed_and_json_round_trips() -> Result<(), DocsightError> {
        use super::{MAX_OBJECT_ID_BYTES, MAX_OBJECT_ID_PREFIX_BYTES, ObjectId};
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        fn assert_copy<T: Copy>() {}
        assert_copy::<ObjectId>();
        assert_eq!(std::mem::size_of::<ObjectId>(), 48);

        let a = ObjectId::new("p", "abc", "node[1]")?;
        let a_copy = a;
        let b = ObjectId::new("tbl", "abc", "node[2]")?;
        let c = ObjectId::from_raw("before-1")?;
        let mut ids = [b, a, c];
        ids.sort();
        let mut expected = [b.as_str(), a.as_str(), c.as_str()];
        expected.sort();
        let actual = [ids[0].as_str(), ids[1].as_str(), ids[2].as_str()];
        assert_eq!(actual, expected);
        assert_eq!(a, a_copy);

        let mut id_hasher = DefaultHasher::new();
        a.hash(&mut id_hasher);
        let mut str_hasher = DefaultHasher::new();
        a.as_str().hash(&mut str_hasher);
        assert_eq!(id_hasher.finish(), str_hasher.finish());

        let json = serde_json::to_string(&a).map_err(|error| DocsightError::InvalidArgument {
            message: error.to_string(),
        })?;
        assert_eq!(json, format!("\"{}\"", a.as_str()));
        let decoded: ObjectId =
            serde_json::from_str(&json).map_err(|error| DocsightError::InvalidArgument {
                message: error.to_string(),
            })?;
        assert_eq!(decoded, a);

        let max_prefix = "a".repeat(MAX_OBJECT_ID_PREFIX_BYTES);
        let at_limit = ObjectId::new(&max_prefix, "abc", "node[1]")?;
        assert_eq!(at_limit.as_str().len(), MAX_OBJECT_ID_BYTES);
        let over_prefix = "a".repeat(MAX_OBJECT_ID_PREFIX_BYTES + 1);
        assert!(ObjectId::new(&over_prefix, "abc", "node[1]").is_err());
        let over_raw = "x".repeat(MAX_OBJECT_ID_BYTES + 1);
        assert!(ObjectId::from_raw(&over_raw).is_err());
        let over_json = format!("\"{over_raw}\"");
        assert!(serde_json::from_str::<ObjectId>(&over_json).is_err());
        assert!(ObjectId::new("", "abc", "node[1]").is_err());
        assert!(ObjectId::from_raw("").is_err());
        assert!(serde_json::from_str::<ObjectId>("\"\"").is_err());
        Ok(())
    }

    #[test]
    fn validates_rectangles_and_intersections() -> Result<(), DocsightError> {
        let first = Rect::new(0.0, 0.0, 20.0, 10.0)?;
        let second = Rect::new(10.0, 5.0, 30.0, 15.0)?;
        assert_eq!(first.width(), 20.0);
        assert_eq!(first.height(), 10.0);
        let expected = Rect::new(10.0, 5.0, 20.0, 10.0)?;
        assert_eq!(first.intersection(second), Some(expected));
        assert!(Rect::new(0.0, 0.0, 0.0, 1.0).is_err());
        assert!(Rect::new(f32::NAN, 0.0, 1.0, 1.0).is_err());
        Ok(())
    }

    #[test]
    fn maps_m2_errors_to_stable_exit_codes() {
        assert_eq!(
            DocsightError::InvalidArgument {
                message: "invalid".to_owned()
            }
            .exit_code(),
            2
        );
        assert_eq!(DocsightError::EncryptedDocument.exit_code(), 12);
        assert_eq!(
            DocsightError::UnsupportedFeature {
                feature: "feature".to_owned()
            }
            .exit_code(),
            20
        );
        assert_eq!(
            DocsightError::BackendFailure {
                backend: "backend".to_owned(),
                message: "failure".to_owned()
            }
            .exit_code(),
            30
        );
    }

    #[test]
    fn maps_verification_failure_to_a_typed_artifact_error() {
        let error = DocsightError::VerificationFailed {
            message: "mismatch".to_owned(),
        };
        assert_eq!(error.exit_code(), 11);
        assert_eq!(error.diagnostic().code, "VERIFICATION_FAILED");
    }
}
