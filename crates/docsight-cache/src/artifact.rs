use crate::entry::{HashingReader, HashingWriter};
use crate::key::{EngineIdentity, hex, is_sha256, update_len_prefixed};
use docsight_core::{DEFAULT_IO_WINDOW_BYTES, DocsightError, DocumentFormat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub const ARTIFACT_KEY_SCHEMA: &str = "docsight.artifact-cache-key/v1";
pub const ARTIFACT_MAGIC: [u8; 4] = *b"DSAB";
pub const ARTIFACT_FORMAT_VERSION: u32 = 1;
pub const ARTIFACT_EXTENSION: &str = "dsab";
pub const ENCRYPTED_ARTIFACT_EXTENSION: &str = "dsabe";

const ARTIFACT_PREFIX_BYTES: usize = 12;
const MAX_ARTIFACT_HEADER_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactBucket {
    Raster,
    Crop,
    Trace,
    Bundle,
    Diff,
}

impl ArtifactBucket {
    pub const ALL: [Self; 5] = [
        Self::Raster,
        Self::Crop,
        Self::Trace,
        Self::Bundle,
        Self::Diff,
    ];

    pub fn dir_name(self) -> &'static str {
        match self {
            Self::Raster => "raster",
            Self::Crop => "crop",
            Self::Trace => "trace",
            Self::Bundle => "bundle",
            Self::Diff => "diff",
        }
    }

    pub fn from_dir_name(name: &str) -> Option<Self> {
        match name {
            "raster" => Some(Self::Raster),
            "crop" => Some(Self::Crop),
            "trace" => Some(Self::Trace),
            "bundle" => Some(Self::Bundle),
            "diff" => Some(Self::Diff),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactCacheKey {
    pub schema: String,
    pub bucket: ArtifactBucket,
    pub engine: EngineIdentity,
    pub inputs: Vec<(DocumentFormat, String)>,
    pub options_fingerprint: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub password_bindings: Vec<String>,
}

impl ArtifactCacheKey {
    pub fn new(
        bucket: ArtifactBucket,
        engine: EngineIdentity,
        inputs: Vec<(DocumentFormat, String)>,
        options_fingerprint: String,
        password_bindings: Vec<String>,
    ) -> Self {
        Self {
            schema: ARTIFACT_KEY_SCHEMA.to_owned(),
            bucket,
            engine,
            inputs,
            options_fingerprint,
            password_bindings,
        }
    }

    pub fn digest_bytes(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        update_len_prefixed(&mut hasher, self.schema.as_bytes());
        update_len_prefixed(&mut hasher, self.bucket.dir_name().as_bytes());
        update_len_prefixed(&mut hasher, self.engine.executable_sha256.as_bytes());
        update_len_prefixed(&mut hasher, self.engine.engine_version.as_bytes());
        update_len_prefixed(&mut hasher, self.engine.ir_schema_version.as_bytes());
        update_len_prefixed(&mut hasher, self.engine.layout_profile.as_bytes());
        update_len_prefixed(&mut hasher, self.engine.layout_font_fingerprint.as_bytes());
        hasher.update((self.inputs.len() as u64).to_be_bytes());
        for (format, sha256) in &self.inputs {
            hasher.update([match format {
                DocumentFormat::Docx => 0_u8,
                DocumentFormat::Pdf => 1_u8,
            }]);
            update_len_prefixed(&mut hasher, sha256.as_bytes());
        }
        update_len_prefixed(&mut hasher, self.options_fingerprint.as_bytes());
        hasher.update((self.password_bindings.len() as u64).to_be_bytes());
        for binding in &self.password_bindings {
            update_len_prefixed(&mut hasher, binding.as_bytes());
        }
        hasher.finalize().into()
    }

    pub fn digest(&self) -> String {
        hex(&self.digest_bytes())
    }

    pub fn is_well_formed(&self) -> bool {
        self.schema == ARTIFACT_KEY_SCHEMA
            && is_sha256(&self.engine.executable_sha256)
            && !self.inputs.is_empty()
            && self.inputs.iter().all(|(_, digest)| is_sha256(digest))
            && is_sha256(&self.options_fingerprint)
            && self
                .password_bindings
                .iter()
                .all(|binding| is_sha256(binding))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactFileRecord {
    pub name: String,
    pub len: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArtifactHeader {
    pub(crate) key: ArtifactCacheKey,
    pub(crate) metadata_len: u64,
    pub(crate) metadata_sha256: String,
    pub(crate) files: Vec<ArtifactFileRecord>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArtifactHit {
    pub metadata: Vec<u8>,
    pub files: Vec<(String, PathBuf)>,
}

pub fn validate_artifact_member_name(name: &str) -> Result<(), DocsightError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
    {
        return Err(DocsightError::InvalidArgument {
            message: format!("invalid cached artifact member name: {name:?}"),
        });
    }
    Ok(())
}

pub(crate) fn encode_artifact_to_writer<W: Write>(
    key: &ArtifactCacheKey,
    metadata: &[u8],
    files: &[(&str, &Path)],
    out: &mut W,
) -> Result<u64, DocsightError> {
    if !key.is_well_formed() {
        return Err(DocsightError::InvalidArgument {
            message: "artifact cache key is malformed".to_owned(),
        });
    }
    let mut records = Vec::with_capacity(files.len());
    for (name, path) in files {
        validate_artifact_member_name(name)?;
        let (len, sha256) = hash_file_stream(path)?;
        records.push(ArtifactFileRecord {
            name: (*name).to_owned(),
            len,
            sha256: hex(&sha256),
        });
    }
    let metadata_sha256 = hex(&Sha256::digest(metadata));
    let header = ArtifactHeader {
        key: key.clone(),
        metadata_len: metadata.len() as u64,
        metadata_sha256,
        files: records,
    };
    let header_bytes =
        serde_json::to_vec(&header).map_err(|error| DocsightError::BackendFailure {
            backend: "docsight-cache".to_owned(),
            message: format!("artifact header could not be serialized: {error}"),
        })?;
    if header_bytes.is_empty() || header_bytes.len() > MAX_ARTIFACT_HEADER_BYTES {
        return Err(DocsightError::InvalidArgument {
            message: format!("artifact cache header exceeds {MAX_ARTIFACT_HEADER_BYTES} bytes"),
        });
    }
    let header_len =
        u32::try_from(header_bytes.len()).map_err(|_| DocsightError::InvalidArgument {
            message: "artifact cache header length exceeds u32".to_owned(),
        })?;
    let mut counter = HashingWriter::new(out);
    counter
        .write_all(&ARTIFACT_MAGIC)
        .and_then(|_| counter.write_all(&ARTIFACT_FORMAT_VERSION.to_be_bytes()))
        .and_then(|_| counter.write_all(&header_len.to_be_bytes()))
        .and_then(|_| counter.write_all(&header_bytes))
        .and_then(|_| counter.write_all(metadata))
        .map_err(artifact_io_error("<artifact-write>"))?;
    let mut buf = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
    for (_, path) in files {
        let mut src = File::open(path).map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        loop {
            let read = src.read(&mut buf).map_err(|source| DocsightError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            if read == 0 {
                break;
            }
            counter
                .write_all(&buf[..read])
                .map_err(artifact_io_error("<artifact-write>"))?;
        }
    }
    counter
        .flush()
        .map_err(artifact_io_error("<artifact-write>"))?;
    let (_, _, written) = counter.finish();
    Ok(written)
}

pub(crate) fn probe_artifact_header<R: Read>(reader: &mut R) -> Option<ArtifactCacheKey> {
    read_artifact_header(reader).ok().map(|header| header.key)
}

pub(crate) fn read_artifact_header<R: Read>(
    reader: &mut R,
) -> Result<ArtifactHeader, crate::entry::EntryRejection> {
    use crate::entry::EntryRejection;
    let mut prefix = [0_u8; ARTIFACT_PREFIX_BYTES];
    reader
        .read_exact(&mut prefix)
        .map_err(|_| EntryRejection::MissingHeader)?;
    if prefix[..4] != ARTIFACT_MAGIC {
        return Err(EntryRejection::InvalidHeader);
    }
    let version = u32::from_be_bytes([prefix[4], prefix[5], prefix[6], prefix[7]]);
    if version != ARTIFACT_FORMAT_VERSION {
        return Err(EntryRejection::InvalidHeader);
    }
    let header_len = u32::from_be_bytes([prefix[8], prefix[9], prefix[10], prefix[11]]) as usize;
    if header_len == 0 || header_len > MAX_ARTIFACT_HEADER_BYTES {
        return Err(EntryRejection::InvalidHeader);
    }
    let mut header_bytes = vec![0_u8; header_len];
    reader
        .read_exact(&mut header_bytes)
        .map_err(|_| EntryRejection::MissingHeader)?;
    let header: ArtifactHeader =
        serde_json::from_slice(&header_bytes).map_err(|_| EntryRejection::InvalidHeader)?;
    if !header.key.is_well_formed() || !is_sha256(&header.metadata_sha256) {
        return Err(EntryRejection::InvalidHeader);
    }
    for file in &header.files {
        if validate_artifact_member_name(&file.name).is_err() || !is_sha256(&file.sha256) {
            return Err(EntryRejection::InvalidHeader);
        }
    }
    Ok(header)
}

pub(crate) fn verify_artifact_stream<R: Read>(
    reader: &mut R,
    expected_key: Option<&ArtifactCacheKey>,
) -> Result<ArtifactHeader, crate::entry::EntryRejection> {
    use crate::entry::EntryRejection;
    let header = read_artifact_header(reader)?;
    if let Some(expected) = expected_key
        && header.key != *expected
    {
        return Err(EntryRejection::KeyMismatch);
    }
    verify_stream_bytes(reader, header.metadata_len, &header.metadata_sha256)?;
    for file in &header.files {
        verify_stream_bytes(reader, file.len, &file.sha256)?;
    }
    let mut extra = [0_u8; 1];
    if reader
        .read(&mut extra)
        .map_err(|_| EntryRejection::PayloadLength)?
        != 0
    {
        return Err(EntryRejection::PayloadLength);
    }
    Ok(header)
}

pub(crate) fn extract_artifact_stream<R: Read>(
    reader: &mut R,
    expected_key: &ArtifactCacheKey,
    extract_dir: &Path,
) -> Result<ArtifactHit, crate::entry::EntryRejection> {
    use crate::entry::EntryRejection;
    let header = read_artifact_header(reader)?;
    if header.key != *expected_key {
        return Err(EntryRejection::KeyMismatch);
    }
    let metadata_len =
        usize::try_from(header.metadata_len).map_err(|_| EntryRejection::PayloadLength)?;
    let mut metadata = Vec::new();
    metadata
        .try_reserve_exact(metadata_len)
        .map_err(|_| EntryRejection::InvalidPayload)?;
    metadata.resize(metadata_len, 0);
    reader
        .read_exact(&mut metadata)
        .map_err(|_| EntryRejection::PayloadLength)?;
    if hex(&Sha256::digest(&metadata)) != header.metadata_sha256 {
        return Err(EntryRejection::PayloadDigest);
    }
    let mut files = Vec::with_capacity(header.files.len());
    let mut buf = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
    for record in &header.files {
        validate_artifact_member_name(&record.name).map_err(|_| EntryRejection::InvalidHeader)?;
        let destination = extract_dir.join(&record.name);
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut dst = options
            .open(&destination)
            .map_err(|_| EntryRejection::InvalidPayload)?;
        let mut hasher = Sha256::new();
        let mut remaining = record.len;
        while remaining > 0 {
            let want = usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
            reader
                .read_exact(&mut buf[..want])
                .map_err(|_| EntryRejection::PayloadLength)?;
            hasher.update(&buf[..want]);
            dst.write_all(&buf[..want])
                .map_err(|_| EntryRejection::InvalidPayload)?;
            remaining -= want as u64;
        }
        dst.sync_all().map_err(|_| EntryRejection::InvalidPayload)?;
        if hex(&hasher.finalize()) != record.sha256 {
            return Err(EntryRejection::PayloadDigest);
        }
        files.push((record.name.clone(), destination));
    }
    let mut extra = [0_u8; 1];
    if reader
        .read(&mut extra)
        .map_err(|_| EntryRejection::PayloadLength)?
        != 0
    {
        return Err(EntryRejection::PayloadLength);
    }
    Ok(ArtifactHit { metadata, files })
}

fn verify_stream_bytes<R: Read>(
    reader: &mut R,
    expected_len: u64,
    expected_sha256: &str,
) -> Result<(), crate::entry::EntryRejection> {
    use crate::entry::EntryRejection;
    let mut remaining = expected_len;
    let mut hasher = HashingReader::new(reader);
    let mut buf = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
    while remaining > 0 {
        let want = usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
        let read = hasher
            .read(&mut buf[..want])
            .map_err(|_| EntryRejection::PayloadLength)?;
        if read == 0 {
            return Err(EntryRejection::PayloadLength);
        }
        remaining -= read as u64;
    }
    let (_, digest, total) = hasher.finalize_into();
    if total != expected_len {
        return Err(EntryRejection::PayloadLength);
    }
    if hex(&digest) != expected_sha256 {
        return Err(EntryRejection::PayloadDigest);
    }
    Ok(())
}

fn hash_file_stream(path: &Path) -> Result<(u64, [u8; 32]), DocsightError> {
    let io_error = |source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut file = File::open(path).map_err(io_error)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
    let mut total = 0_u64;
    loop {
        let read = file.read(&mut buf).map_err(io_error)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        total = total
            .checked_add(read as u64)
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "artifact cache file bytes".to_owned(),
                limit: u64::MAX,
            })?;
    }
    Ok((total, hasher.finalize().into()))
}

fn artifact_io_error(context: &'static str) -> impl FnOnce(io::Error) -> DocsightError {
    move |source| DocsightError::Io {
        path: PathBuf::from(context),
        source,
    }
}
