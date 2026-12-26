use crate::key::{CacheKey, EngineIdentity, decode_sha256, hex};
use docsight_core::{DocsightError, Document, DocumentFormat, IrVersion, validate_canonical};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

pub const ENTRY_MAGIC: [u8; 4] = *b"DSCH";
pub const ENTRY_FORMAT_VERSION: u32 = 2;
const ENTRY_COMPRESSION_LEVEL: u32 = 3;
const HEADER_PREFIX_BYTES: usize = 12;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_DECOMPRESSED_ENTRY_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryProducer {
    InProcess,
    SandboxWorker,
}

struct EntryHeader {
    key: CacheKey,
    producer: EntryProducer,
    raw_payload_bytes: u64,
    compressed_payload_bytes: u64,
    raw_payload_sha256: [u8; 32],
    compressed_payload_sha256: [u8; 32],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryRejection {
    MissingHeader,
    InvalidHeader,
    KeyMismatch,
    PayloadLength,
    PayloadDigest,
    InvalidPayload,
    DocumentIdentity,
    IrVersion,
    NonCanonical,
}

impl EntryRejection {
    pub fn code(self) -> &'static str {
        match self {
            Self::MissingHeader => "missing_header",
            Self::InvalidHeader => "invalid_header",
            Self::KeyMismatch => "key_mismatch",
            Self::PayloadLength => "payload_length",
            Self::PayloadDigest => "payload_digest",
            Self::InvalidPayload => "invalid_payload",
            Self::DocumentIdentity => "document_identity",
            Self::IrVersion => "ir_version",
            Self::NonCanonical => "non_canonical",
        }
    }
}

pub fn encode_entry(
    key: &CacheKey,
    document: &Document,
    producer: EntryProducer,
) -> Result<Vec<u8>, DocsightError> {
    if document.sha256 != key.document_sha256
        || document.format != key.document_format
        || document.version != IrVersion::current()
        || key.engine.ir_schema_version != document.version.schema_version
        || !key.is_well_formed()
    {
        return Err(write_rejected(
            "the document IR does not match the cache key".to_owned(),
        ));
    }
    validate_canonical(document).map_err(|error| write_rejected(error.to_string()))?;
    let raw_payload = serde_json::to_vec(document).map_err(serialization_failure)?;
    if raw_payload.len() as u64 > MAX_DECOMPRESSED_ENTRY_BYTES {
        return Err(DocsightError::ResourceLimit {
            resource: "cache uncompressed entry bytes".to_owned(),
            limit: MAX_DECOMPRESSED_ENTRY_BYTES,
        });
    }
    let raw_sha: [u8; 32] = Sha256::digest(&raw_payload).into();
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(ENTRY_COMPRESSION_LEVEL));
    encoder
        .write_all(&raw_payload)
        .map_err(compression_failure)?;
    let compressed = encoder.finish().map_err(compression_failure)?;
    let compressed_sha: [u8; 32] = Sha256::digest(&compressed).into();

    let header = EntryHeader {
        key: key.clone(),
        producer,
        raw_payload_bytes: raw_payload.len() as u64,
        compressed_payload_bytes: compressed.len() as u64,
        raw_payload_sha256: raw_sha,
        compressed_payload_sha256: compressed_sha,
    };
    let header_bytes = encode_header(&header).map_err(write_rejected)?;
    let header_len = u32::try_from(header_bytes.len())
        .map_err(|_| write_rejected("header exceeds u32".to_owned()))?;
    if header_bytes.len() > MAX_HEADER_BYTES {
        return Err(write_rejected(format!(
            "header exceeds {MAX_HEADER_BYTES} bytes"
        )));
    }

    let mut out = Vec::with_capacity(HEADER_PREFIX_BYTES + header_bytes.len() + compressed.len());
    out.extend_from_slice(&ENTRY_MAGIC);
    out.extend_from_slice(&ENTRY_FORMAT_VERSION.to_be_bytes());
    out.extend_from_slice(&header_len.to_be_bytes());
    out.extend_from_slice(&header_bytes);
    out.extend_from_slice(&compressed);
    Ok(out)
}

pub fn verify_entry(bytes: &[u8], expected: &CacheKey) -> Result<EntryProducer, EntryRejection> {
    let (header, payload) = split_entry(bytes)?;
    if header.key != *expected {
        return Err(EntryRejection::KeyMismatch);
    }
    verify_payload_bytes(&header, payload)?;
    Ok(header.producer)
}

pub fn decode_entry(bytes: &[u8], expected: &CacheKey) -> Result<Document, EntryRejection> {
    let (header, payload) = split_entry(bytes)?;
    if header.key != *expected {
        return Err(EntryRejection::KeyMismatch);
    }
    verify_payload_bytes(&header, payload)?;
    decode_payload(&header, payload)
}

pub fn decode_untrusted_entry(
    bytes: &[u8],
    expected: &CacheKey,
) -> Result<Document, EntryRejection> {
    let document = decode_entry(bytes, expected)?;
    validate_canonical(&document).map_err(|_| EntryRejection::NonCanonical)?;
    Ok(document)
}

pub(crate) fn verify_and_decode_untrusted_entry(
    bytes: &[u8],
    expected: &CacheKey,
) -> Result<Document, EntryRejection> {
    decode_untrusted_entry(bytes, expected)
}

pub(crate) struct EntryInspectionFailure {
    pub(crate) key: Option<CacheKey>,
    pub(crate) rejection: EntryRejection,
}

pub(crate) fn inspect_untrusted_entry(
    bytes: &[u8],
) -> Result<(CacheKey, Document), Box<EntryInspectionFailure>> {
    let (header, payload) = split_entry(bytes).map_err(|rejection| {
        Box::new(EntryInspectionFailure {
            key: None,
            rejection,
        })
    })?;
    if !header.key.is_well_formed() {
        return Err(Box::new(EntryInspectionFailure {
            key: None,
            rejection: EntryRejection::InvalidHeader,
        }));
    }
    if let Err(rejection) = verify_payload_bytes(&header, payload) {
        return Err(Box::new(EntryInspectionFailure {
            key: None,
            rejection,
        }));
    }
    let key = header.key.clone();
    let document = decode_payload(&header, payload).map_err(|rejection| {
        Box::new(EntryInspectionFailure {
            key: Some(key.clone()),
            rejection,
        })
    })?;
    validate_canonical(&document).map_err(|_| {
        Box::new(EntryInspectionFailure {
            key: Some(key.clone()),
            rejection: EntryRejection::NonCanonical,
        })
    })?;
    Ok((key, document))
}

pub(crate) fn probe_header(bytes: &[u8]) -> Option<(CacheKey, EntryProducer)> {
    split_entry(bytes)
        .ok()
        .map(|(header, _)| (header.key, header.producer))
}

fn encode_header(header: &EntryHeader) -> Result<Vec<u8>, String> {
    let doc_sha = decode_sha256(&header.key.document_sha256)
        .ok_or_else(|| "invalid document sha256".to_owned())?;
    let exe_sha = decode_sha256(&header.key.engine.executable_sha256)
        .ok_or_else(|| "invalid executable sha256".to_owned())?;
    let mut out = Vec::with_capacity(256);
    out.push(match header.producer {
        EntryProducer::InProcess => 0,
        EntryProducer::SandboxWorker => 1,
    });
    write_str(&mut out, &header.key.schema)?;
    write_str(&mut out, &header.key.artifact)?;
    out.extend_from_slice(&doc_sha);
    out.push(match header.key.document_format {
        DocumentFormat::Docx => 0,
        DocumentFormat::Pdf => 1,
    });
    out.extend_from_slice(&exe_sha);
    write_str(&mut out, &header.key.engine.engine_version)?;
    write_str(&mut out, &header.key.engine.ir_schema_version)?;
    write_str(&mut out, &header.key.engine.layout_profile)?;
    write_str(&mut out, &header.key.engine.layout_font_fingerprint)?;
    out.extend_from_slice(&header.raw_payload_bytes.to_be_bytes());
    out.extend_from_slice(&header.compressed_payload_bytes.to_be_bytes());
    out.extend_from_slice(&header.raw_payload_sha256);
    out.extend_from_slice(&header.compressed_payload_sha256);
    Ok(out)
}

fn write_str(out: &mut Vec<u8>, text: &str) -> Result<(), String> {
    let len = u32::try_from(text.len()).map_err(|_| "header string exceeds u32".to_owned())?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

fn split_entry(bytes: &[u8]) -> Result<(EntryHeader, &[u8]), EntryRejection> {
    if bytes.len() < HEADER_PREFIX_BYTES {
        return Err(EntryRejection::MissingHeader);
    }
    if bytes[..4] != ENTRY_MAGIC {
        return Err(EntryRejection::InvalidHeader);
    }
    let version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != ENTRY_FORMAT_VERSION {
        return Err(EntryRejection::InvalidHeader);
    }
    let header_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    if header_len == 0 || header_len > MAX_HEADER_BYTES {
        return Err(EntryRejection::InvalidHeader);
    }
    let header_end = HEADER_PREFIX_BYTES
        .checked_add(header_len)
        .ok_or(EntryRejection::InvalidHeader)?;
    if bytes.len() < header_end {
        return Err(EntryRejection::MissingHeader);
    }
    let header = decode_header(&bytes[HEADER_PREFIX_BYTES..header_end])?;
    Ok((header, &bytes[header_end..]))
}

fn decode_header(bytes: &[u8]) -> Result<EntryHeader, EntryRejection> {
    let mut reader = HeaderReader { bytes, cursor: 0 };
    let producer = match reader.read_u8()? {
        0 => EntryProducer::InProcess,
        1 => EntryProducer::SandboxWorker,
        _ => return Err(EntryRejection::InvalidHeader),
    };
    let schema = reader.read_str()?;
    let artifact = reader.read_str()?;
    let document_sha256 = hex(&reader.read_array::<32>()?);
    let document_format = match reader.read_u8()? {
        0 => DocumentFormat::Docx,
        1 => DocumentFormat::Pdf,
        _ => return Err(EntryRejection::InvalidHeader),
    };
    let executable_sha256 = hex(&reader.read_array::<32>()?);
    let engine_version = reader.read_str()?;
    let ir_schema_version = reader.read_str()?;
    let layout_profile = reader.read_str()?;
    let layout_font_fingerprint = reader.read_str()?;
    let raw_payload_bytes = reader.read_u64()?;
    let compressed_payload_bytes = reader.read_u64()?;
    let raw_payload_sha256 = reader.read_array::<32>()?;
    let compressed_payload_sha256 = reader.read_array::<32>()?;
    if reader.cursor != bytes.len() {
        return Err(EntryRejection::InvalidHeader);
    }
    if raw_payload_bytes > MAX_DECOMPRESSED_ENTRY_BYTES {
        return Err(EntryRejection::InvalidHeader);
    }
    let key = CacheKey {
        schema,
        artifact,
        document_sha256,
        document_format,
        engine: EngineIdentity {
            executable_sha256,
            engine_version,
            ir_schema_version,
            layout_profile,
            layout_font_fingerprint,
        },
    };
    if !key.is_well_formed() {
        return Err(EntryRejection::InvalidHeader);
    }
    Ok(EntryHeader {
        key,
        producer,
        raw_payload_bytes,
        compressed_payload_bytes,
        raw_payload_sha256,
        compressed_payload_sha256,
    })
}

fn verify_payload_bytes(header: &EntryHeader, payload: &[u8]) -> Result<(), EntryRejection> {
    if payload.len() as u64 != header.compressed_payload_bytes {
        return Err(EntryRejection::PayloadLength);
    }
    let digest: [u8; 32] = Sha256::digest(payload).into();
    if digest != header.compressed_payload_sha256 {
        return Err(EntryRejection::PayloadDigest);
    }
    Ok(())
}

fn decode_payload(header: &EntryHeader, payload: &[u8]) -> Result<Document, EntryRejection> {
    if header.raw_payload_bytes > MAX_DECOMPRESSED_ENTRY_BYTES {
        return Err(EntryRejection::InvalidPayload);
    }
    let mut decoder = ZlibDecoder::new(payload).take(header.raw_payload_bytes.saturating_add(1));
    let mut raw = Vec::new();
    let expected_cap =
        usize::try_from(header.raw_payload_bytes).map_err(|_| EntryRejection::InvalidPayload)?;
    if raw
        .try_reserve_exact(expected_cap.min(16 * 1024 * 1024))
        .is_err()
    {
        return Err(EntryRejection::InvalidPayload);
    }
    decoder
        .read_to_end(&mut raw)
        .map_err(|_| EntryRejection::InvalidPayload)?;
    if raw.len() as u64 != header.raw_payload_bytes {
        return Err(EntryRejection::InvalidPayload);
    }
    let raw_digest: [u8; 32] = Sha256::digest(&raw).into();
    if raw_digest != header.raw_payload_sha256 {
        return Err(EntryRejection::InvalidPayload);
    }
    let document: Document =
        serde_json::from_slice(&raw).map_err(|_| EntryRejection::InvalidPayload)?;
    if document.sha256 != header.key.document_sha256
        || document.format != header.key.document_format
    {
        return Err(EntryRejection::DocumentIdentity);
    }
    if document.version != IrVersion::current()
        || header.key.engine.ir_schema_version != document.version.schema_version
    {
        return Err(EntryRejection::IrVersion);
    }
    Ok(document)
}

struct HeaderReader<'a> {
    bytes: &'a [u8],
    cursor: usize,
}

impl<'a> HeaderReader<'a> {
    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], EntryRejection> {
        let end = self
            .cursor
            .checked_add(len)
            .ok_or(EntryRejection::InvalidHeader)?;
        let slice = self
            .bytes
            .get(self.cursor..end)
            .ok_or(EntryRejection::InvalidHeader)?;
        self.cursor = end;
        Ok(slice)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], EntryRejection> {
        let slice = self.read_bytes(N)?;
        let mut out = [0_u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    fn read_u8(&mut self) -> Result<u8, EntryRejection> {
        Ok(self.read_array::<1>()?[0])
    }

    fn read_u32(&mut self) -> Result<u32, EntryRejection> {
        Ok(u32::from_be_bytes(self.read_array::<4>()?))
    }

    fn read_u64(&mut self) -> Result<u64, EntryRejection> {
        Ok(u64::from_be_bytes(self.read_array::<8>()?))
    }

    fn read_str(&mut self) -> Result<String, EntryRejection> {
        let len = self.read_u32()? as usize;
        let slice = self.read_bytes(len)?;
        std::str::from_utf8(slice)
            .map(str::to_owned)
            .map_err(|_| EntryRejection::InvalidHeader)
    }
}

fn write_rejected(reason: String) -> DocsightError {
    DocsightError::BackendFailure {
        backend: "docsight-cache".to_owned(),
        message: format!("the document IR was not written to the cache: {reason}"),
    }
}

fn serialization_failure(error: serde_json::Error) -> DocsightError {
    DocsightError::BackendFailure {
        backend: "docsight-cache".to_owned(),
        message: format!("cache entry could not be serialized: {error}"),
    }
}

fn compression_failure(error: std::io::Error) -> DocsightError {
    DocsightError::BackendFailure {
        backend: "docsight-cache".to_owned(),
        message: format!("cache entry could not be compressed: {error}"),
    }
}
