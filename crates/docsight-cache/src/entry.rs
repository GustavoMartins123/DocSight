use crate::key::{CacheKey, EngineIdentity, decode_sha256, hex};
use docsight_core::{
    DEFAULT_IO_WINDOW_BYTES, DocsightError, Document, DocumentFormat, IrVersion, validate_canonical,
};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const ENTRY_MAGIC: [u8; 4] = *b"DSCH";
pub const ENTRY_FORMAT_VERSION: u32 = 2;
const ENTRY_FORMAT_VERSION_BOUND: u32 = 3;
const ENTRY_COMPRESSION_LEVEL: u32 = 3;
const HEADER_PREFIX_BYTES: usize = 12;
const MAX_HEADER_BYTES: usize = 16 * 1024;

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

pub(crate) struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
    written: u64,
}

impl<W: Write> HashingWriter<W> {
    pub(crate) fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            written: 0,
        }
    }

    pub(crate) fn finish(self) -> (W, [u8; 32], u64) {
        (self.inner, self.hasher.finalize().into(), self.written)
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let count = self.inner.write(buf)?;
        self.hasher.update(&buf[..count]);
        self.written = self
            .written
            .checked_add(count as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "write counter overflow"))?;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub(crate) struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
    read_bytes: u64,
}

impl<R: Read> HashingReader<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            read_bytes: 0,
        }
    }

    pub(crate) fn bytes_read(&self) -> u64 {
        self.read_bytes
    }

    pub(crate) fn finalize_into(self) -> (R, [u8; 32], u64) {
        (self.inner, self.hasher.finalize().into(), self.read_bytes)
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buf)?;
        if count > 0 {
            self.hasher.update(&buf[..count]);
            self.read_bytes = self.read_bytes.checked_add(count as u64).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "read counter overflow")
            })?;
        }
        Ok(count)
    }
}

pub fn encode_entry(
    key: &CacheKey,
    document: &Document,
    producer: EntryProducer,
) -> Result<Vec<u8>, DocsightError> {
    validate_encode_inputs(key, document)?;
    let mut compressed = Vec::new();
    let header = stream_encode_payload(key, document, producer, &mut compressed)?;
    let header_bytes = encode_header_frame(&header)?;
    let mut out = Vec::with_capacity(header_bytes.len() + compressed.len());
    out.extend_from_slice(&header_bytes);
    out.extend_from_slice(&compressed);
    Ok(out)
}

pub fn encode_entry_to_file(
    key: &CacheKey,
    document: &Document,
    producer: EntryProducer,
    temp_dir: &Path,
    staging_path: &Path,
) -> Result<u64, DocsightError> {
    validate_encode_inputs(key, document)?;
    let temp_io_err = |source| DocsightError::Io {
        path: temp_dir.to_path_buf(),
        source,
    };
    let staging_io_err = |source| DocsightError::Io {
        path: staging_path.to_path_buf(),
        source,
    };
    let mut payload_file = tempfile::tempfile_in(temp_dir).map_err(temp_io_err)?;
    let header = {
        let buffered = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, &mut payload_file);
        let (mut writer, header) =
            stream_encode_payload_returning_writer(key, document, producer, buffered)?;
        writer.flush().map_err(temp_io_err)?;
        header
    };
    payload_file.seek(SeekFrom::Start(0)).map_err(temp_io_err)?;
    let header_frame = encode_header_frame(&header)?;

    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let out_file = options.open(staging_path).map_err(staging_io_err)?;
    let mut out = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, out_file);
    out.write_all(&header_frame).map_err(staging_io_err)?;
    let mut copied = 0_u64;
    let mut copy_buf = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
    loop {
        let read = payload_file.read(&mut copy_buf).map_err(temp_io_err)?;
        if read == 0 {
            break;
        }
        out.write_all(&copy_buf[..read]).map_err(staging_io_err)?;
        copied = copied
            .checked_add(read as u64)
            .ok_or_else(|| write_rejected("entry byte count overflow".to_owned()))?;
    }
    if copied != header.compressed_payload_bytes {
        return Err(write_rejected(
            "compressed payload size disagreed with header".to_owned(),
        ));
    }
    out.flush().map_err(staging_io_err)?;
    let inner = out
        .into_inner()
        .map_err(|error| staging_io_err(error.into_error()))?;
    inner.sync_all().map_err(staging_io_err)?;
    (header_frame.len() as u64)
        .checked_add(copied)
        .ok_or_else(|| write_rejected("entry total byte count overflow".to_owned()))
}

fn validate_encode_inputs(key: &CacheKey, document: &Document) -> Result<(), DocsightError> {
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
    validate_canonical(document).map_err(|error| write_rejected(error.to_string()))
}

fn stream_encode_payload<W: Write>(
    key: &CacheKey,
    document: &Document,
    producer: EntryProducer,
    out: W,
) -> Result<EntryHeader, DocsightError> {
    let (_, header) = stream_encode_payload_returning_writer(key, document, producer, out)?;
    Ok(header)
}

fn stream_encode_payload_returning_writer<W: Write>(
    key: &CacheKey,
    document: &Document,
    producer: EntryProducer,
    out: W,
) -> Result<(W, EntryHeader), DocsightError> {
    let compressed_hasher = HashingWriter::new(out);
    let encoder = ZlibEncoder::new(compressed_hasher, Compression::new(ENTRY_COMPRESSION_LEVEL));
    let mut raw_hasher = HashingWriter::new(encoder);
    serde_json::to_writer(&mut raw_hasher, document).map_err(serialization_failure)?;
    let (encoder, raw_payload_sha256, raw_payload_bytes) = raw_hasher.finish();
    let compressed_hasher = encoder.finish().map_err(compression_failure)?;
    let (writer, compressed_payload_sha256, compressed_payload_bytes) = compressed_hasher.finish();
    Ok((
        writer,
        EntryHeader {
            key: key.clone(),
            producer,
            raw_payload_bytes,
            compressed_payload_bytes,
            raw_payload_sha256,
            compressed_payload_sha256,
        },
    ))
}

pub(crate) fn encode_entry_to_anonymous_file(
    key: &CacheKey,
    document: &Document,
    producer: EntryProducer,
    temp_dir: &Path,
) -> Result<(File, u64), DocsightError> {
    validate_encode_inputs(key, document)?;
    let temp_io_err = |source| DocsightError::Io {
        path: temp_dir.to_path_buf(),
        source,
    };
    let mut payload_file = tempfile::tempfile_in(temp_dir).map_err(temp_io_err)?;
    let header = {
        let buffered = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, &mut payload_file);
        let (mut writer, header) =
            stream_encode_payload_returning_writer(key, document, producer, buffered)?;
        writer.flush().map_err(temp_io_err)?;
        header
    };
    payload_file.seek(SeekFrom::Start(0)).map_err(temp_io_err)?;
    let header_frame = encode_header_frame(&header)?;
    let mut out_file = tempfile::tempfile_in(temp_dir).map_err(temp_io_err)?;
    let copied = write_header_and_payload(
        &header_frame,
        &mut payload_file,
        &header,
        &mut out_file,
        temp_dir,
    )?;
    out_file.seek(SeekFrom::Start(0)).map_err(temp_io_err)?;
    let total = (header_frame.len() as u64)
        .checked_add(copied)
        .ok_or_else(|| write_rejected("entry total byte count overflow".to_owned()))?;
    Ok((out_file, total))
}

fn write_header_and_payload(
    header_frame: &[u8],
    payload_file: &mut File,
    header: &EntryHeader,
    out_file: &mut File,
    err_path: &Path,
) -> Result<u64, DocsightError> {
    let io_err = |source| DocsightError::Io {
        path: err_path.to_path_buf(),
        source,
    };
    let mut out = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, out_file);
    out.write_all(header_frame).map_err(io_err)?;
    let mut copied = 0_u64;
    let mut copy_buf = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
    loop {
        let read = payload_file.read(&mut copy_buf).map_err(io_err)?;
        if read == 0 {
            break;
        }
        out.write_all(&copy_buf[..read]).map_err(io_err)?;
        copied = copied
            .checked_add(read as u64)
            .ok_or_else(|| write_rejected("entry byte count overflow".to_owned()))?;
    }
    if copied != header.compressed_payload_bytes {
        return Err(write_rejected(
            "compressed payload size disagreed with header".to_owned(),
        ));
    }
    out.flush().map_err(io_err)?;
    let inner = out
        .into_inner()
        .map_err(|error| io_err(error.into_error()))?;
    inner.sync_all().map_err(io_err)?;
    Ok(copied)
}

fn encode_header_frame(header: &EntryHeader) -> Result<Vec<u8>, DocsightError> {
    let header_bytes = encode_header(header).map_err(write_rejected)?;
    let header_len = u32::try_from(header_bytes.len())
        .map_err(|_| write_rejected("header exceeds u32".to_owned()))?;
    if header_bytes.len() > MAX_HEADER_BYTES {
        return Err(write_rejected(format!(
            "header exceeds {MAX_HEADER_BYTES} bytes"
        )));
    }
    let version = if header.key.password_binding.is_some() {
        ENTRY_FORMAT_VERSION_BOUND
    } else {
        ENTRY_FORMAT_VERSION
    };
    let mut frame = Vec::with_capacity(HEADER_PREFIX_BYTES + header_bytes.len());
    frame.extend_from_slice(&ENTRY_MAGIC);
    frame.extend_from_slice(&version.to_be_bytes());
    frame.extend_from_slice(&header_len.to_be_bytes());
    frame.extend_from_slice(&header_bytes);
    Ok(frame)
}

pub fn verify_entry(bytes: &[u8], expected: &CacheKey) -> Result<EntryProducer, EntryRejection> {
    verify_entry_from_reader(Cursor::new(bytes), expected)
}

pub fn verify_entry_from_reader<R: Read>(
    mut reader: R,
    expected: &CacheKey,
) -> Result<EntryProducer, EntryRejection> {
    let header = read_entry_header(&mut reader)?;
    if header.key != *expected {
        return Err(EntryRejection::KeyMismatch);
    }
    verify_payload_stream(&mut reader, &header)?;
    Ok(header.producer)
}

pub fn decode_entry(bytes: &[u8], expected: &CacheKey) -> Result<Document, EntryRejection> {
    decode_entry_from_reader(Cursor::new(bytes), expected)
}

pub fn decode_entry_from_reader<R: Read>(
    mut reader: R,
    expected: &CacheKey,
) -> Result<Document, EntryRejection> {
    let header = read_entry_header(&mut reader)?;
    if header.key != *expected {
        return Err(EntryRejection::KeyMismatch);
    }
    decode_payload_stream(&mut reader, &header)
}

pub fn decode_untrusted_entry(
    bytes: &[u8],
    expected: &CacheKey,
) -> Result<Document, EntryRejection> {
    decode_untrusted_entry_from_reader(Cursor::new(bytes), expected)
}

pub fn decode_untrusted_entry_from_reader<R: Read>(
    reader: R,
    expected: &CacheKey,
) -> Result<Document, EntryRejection> {
    let document = decode_entry_from_reader(reader, expected)?;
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

pub(crate) fn inspect_untrusted_entry_from_reader<R: Read>(
    mut reader: R,
) -> Result<(CacheKey, Document), Box<EntryInspectionFailure>> {
    let header = read_entry_header(&mut reader).map_err(|rejection| {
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
    let key = header.key.clone();
    let document = decode_payload_stream(&mut reader, &header).map_err(|rejection| {
        let report_key = match rejection {
            EntryRejection::PayloadLength | EntryRejection::PayloadDigest => None,
            _ => Some(key.clone()),
        };
        Box::new(EntryInspectionFailure {
            key: report_key,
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

pub(crate) fn probe_header_from_reader<R: Read>(
    mut reader: R,
) -> Option<(CacheKey, EntryProducer)> {
    read_entry_header(&mut reader)
        .ok()
        .map(|header| (header.key, header.producer))
}

fn read_entry_header<R: Read>(reader: &mut R) -> Result<EntryHeader, EntryRejection> {
    let mut prefix = [0_u8; HEADER_PREFIX_BYTES];
    if !read_exact_allowing_short_eof(reader, &mut prefix)? {
        return Err(EntryRejection::MissingHeader);
    }
    if prefix[..4] != ENTRY_MAGIC {
        return Err(EntryRejection::InvalidHeader);
    }
    let version = u32::from_be_bytes([prefix[4], prefix[5], prefix[6], prefix[7]]);
    if version != ENTRY_FORMAT_VERSION && version != ENTRY_FORMAT_VERSION_BOUND {
        return Err(EntryRejection::InvalidHeader);
    }
    let header_len = u32::from_be_bytes([prefix[8], prefix[9], prefix[10], prefix[11]]) as usize;
    if header_len == 0 || header_len > MAX_HEADER_BYTES {
        return Err(EntryRejection::InvalidHeader);
    }
    let mut header_bytes = vec![0_u8; header_len];
    if !read_exact_allowing_short_eof(reader, &mut header_bytes)? {
        return Err(EntryRejection::MissingHeader);
    }
    decode_header(&header_bytes, version == ENTRY_FORMAT_VERSION_BOUND)
}

fn read_exact_allowing_short_eof<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
) -> Result<bool, EntryRejection> {
    let mut filled = 0_usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => return Ok(false),
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(EntryRejection::MissingHeader),
        }
    }
    Ok(true)
}

fn verify_payload_stream<R: Read>(
    reader: &mut R,
    header: &EntryHeader,
) -> Result<(), EntryRejection> {
    let mut hasher = HashingReader::new(reader);
    let mut buf = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
    loop {
        let read = hasher
            .read(&mut buf)
            .map_err(|_| EntryRejection::PayloadLength)?;
        if read == 0 {
            break;
        }
        if hasher.bytes_read() > header.compressed_payload_bytes {
            return Err(EntryRejection::PayloadLength);
        }
    }
    let (_, digest, total) = hasher.finalize_into();
    if total != header.compressed_payload_bytes {
        return Err(EntryRejection::PayloadLength);
    }
    if digest != header.compressed_payload_sha256 {
        return Err(EntryRejection::PayloadDigest);
    }
    Ok(())
}

fn decode_payload_stream<R: Read>(
    reader: &mut R,
    header: &EntryHeader,
) -> Result<Document, EntryRejection> {
    let compressed_hasher = HashingReader::new(reader);
    let decoder = ZlibDecoder::new(compressed_hasher);
    let mut raw_hasher =
        HashingReader::new(decoder.take(header.raw_payload_bytes.saturating_add(1)));

    let decode_result: Result<Document, serde_json::Error> = {
        let mut deserializer = serde_json::Deserializer::from_reader(&mut raw_hasher);
        Document::deserialize(&mut deserializer).and_then(|document| {
            deserializer.end()?;
            Ok(document)
        })
    };

    let raw_drain_ok = drain_to_eof(&mut raw_hasher).is_ok();
    let (limited_decoder, raw_digest, raw_total) = raw_hasher.finalize_into();
    let decoder = limited_decoder.into_inner();
    let mut compressed_hasher = decoder.into_inner();
    drain_to_eof(&mut compressed_hasher).map_err(|_| EntryRejection::PayloadLength)?;
    let (_, compressed_digest, compressed_total) = compressed_hasher.finalize_into();

    if compressed_total != header.compressed_payload_bytes {
        return Err(EntryRejection::PayloadLength);
    }
    if compressed_digest != header.compressed_payload_sha256 {
        return Err(EntryRejection::PayloadDigest);
    }
    if !raw_drain_ok
        || raw_total != header.raw_payload_bytes
        || raw_digest != header.raw_payload_sha256
    {
        return Err(EntryRejection::InvalidPayload);
    }
    let document = decode_result.map_err(|_| EntryRejection::InvalidPayload)?;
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

fn drain_to_eof<R: Read>(reader: &mut R) -> io::Result<()> {
    let mut buf = [0_u8; 8 * 1024];
    loop {
        let read = reader.read(&mut buf)?;
        if read == 0 {
            return Ok(());
        }
    }
}

pub(crate) fn stream_file_sha256(path: &Path) -> Result<Option<(u64, [u8; 32])>, DocsightError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(DocsightError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let mut reader = HashingReader::new(BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, file));
    let mut buf = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
    loop {
        let read = reader.read(&mut buf).map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if read == 0 {
            break;
        }
    }
    let (_, digest, total) = reader.finalize_into();
    Ok(Some((total, digest)))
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
    if let Some(binding) = &header.key.password_binding {
        let binding_bytes =
            decode_sha256(binding).ok_or_else(|| "invalid password binding sha256".to_owned())?;
        out.extend_from_slice(&binding_bytes);
    }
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

fn decode_header(bytes: &[u8], has_password_binding: bool) -> Result<EntryHeader, EntryRejection> {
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
    let password_binding = if has_password_binding {
        Some(hex(&reader.read_array::<32>()?))
    } else {
        None
    };
    let raw_payload_bytes = reader.read_u64()?;
    let compressed_payload_bytes = reader.read_u64()?;
    let raw_payload_sha256 = reader.read_array::<32>()?;
    let compressed_payload_sha256 = reader.read_array::<32>()?;
    if reader.cursor != bytes.len() {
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
        password_binding,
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
