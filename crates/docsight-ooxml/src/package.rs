use docsight_core::DocsightError;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Cursor, Read};
use zip::ZipArchive;

pub const MAX_PACKAGE_ENTRIES: usize = 2_048;
pub const MAX_TOTAL_UNCOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_XML_PART_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_BINARY_PART_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_COMPRESSION_RATIO: u64 = 200;
const CENTRAL_DIRECTORY_HEADER_BYTES: usize = 46;
const LOCAL_FILE_HEADER_BYTES: usize = 30;
const END_OF_CENTRAL_DIRECTORY_BYTES: usize = 22;
const DATA_DESCRIPTOR_FLAG: u16 = 0x0008;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpcPartDigest {
    pub size_bytes: u64,
    pub sha256: String,
}

struct StreamedPartDigest {
    size_bytes: u64,
    sha256: String,
    image_format: &'static str,
}

struct RatioCheckedReader<R> {
    inner: R,
    ratio_limit: u64,
    part_resource: &'static str,
    part_limit: u64,
    remaining_archive: u64,
    inflated_bytes: u64,
    limit_error: Option<DocsightError>,
}

impl<R> RatioCheckedReader<R> {
    fn new(
        inner: R,
        compressed_size: u64,
        part_resource: &'static str,
        part_limit: u64,
        remaining_archive: u64,
    ) -> Result<Self, DocsightError> {
        let ratio_limit = compressed_size
            .checked_mul(MAX_COMPRESSION_RATIO)
            .ok_or_else(|| resource_limit("package compression ratio", MAX_COMPRESSION_RATIO))?;
        Ok(Self {
            inner,
            ratio_limit,
            part_resource,
            part_limit,
            remaining_archive,
            inflated_bytes: 0,
            limit_error: None,
        })
    }

    fn max_allowed(&self) -> u64 {
        self.ratio_limit
            .min(self.part_limit)
            .min(self.remaining_archive)
    }

    fn violation(&self, attempted: u64) -> Option<DocsightError> {
        if attempted > self.ratio_limit {
            Some(resource_limit(
                "package compression ratio",
                MAX_COMPRESSION_RATIO,
            ))
        } else if attempted > self.part_limit {
            Some(resource_limit(self.part_resource, self.part_limit))
        } else if attempted > self.remaining_archive {
            Some(resource_limit(
                "package uncompressed size",
                MAX_TOTAL_UNCOMPRESSED_BYTES,
            ))
        } else {
            None
        }
    }

    fn take_limit_error(&mut self) -> Option<DocsightError> {
        self.limit_error.take()
    }
}

impl<R: Read> Read for RatioCheckedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let remaining = self.max_allowed().saturating_sub(self.inflated_bytes);
        let buf_len =
            u64::try_from(buf.len()).map_err(|_| io::Error::other("buffer size overflow"))?;
        let read_len = usize::try_from(remaining.saturating_add(1).min(buf_len))
            .map_err(|_| io::Error::other("read length overflow"))?;
        let read = self.inner.read(&mut buf[..read_len])?;
        if read == 0 {
            return Ok(0);
        }
        let read_u64 =
            u64::try_from(read).map_err(|_| io::Error::other("read byte count overflow"))?;
        let Some(next) = self.inflated_bytes.checked_add(read_u64) else {
            self.limit_error = Some(resource_limit(self.part_resource, self.part_limit));
            return Err(io::Error::other("inflated byte count overflow"));
        };
        if let Some(error) = self.violation(next) {
            self.limit_error = Some(error);
            return Err(io::Error::other("OPC package resource limit exceeded"));
        }
        self.inflated_bytes = next;
        Ok(read)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MediaPolicy {
    Skip,
    MetadataOnly,
    #[default]
    HashAndLoad,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MediaPartMetadata {
    pub path: String,
    pub format: String,
    pub compressed_size_bytes: u64,
    pub declared_size_bytes: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ArchiveStats {
    pub preflight_count: u64,
    pub archive_open_count: u64,
    pub media_decompressed_count: u64,
    pub media_hashed_count: u64,
    pub media_inflated_bytes: u64,
}

pub struct DocxArchive<'a> {
    archive: ZipArchive<Cursor<&'a [u8]>>,
    remaining_archive: u64,
    stats: ArchiveStats,
}

impl<'a> DocxArchive<'a> {
    pub fn open(bytes: &'a [u8]) -> Result<Self, DocsightError> {
        preflight_archive(bytes)?;
        let cursor = Cursor::new(bytes);
        let mut archive = ZipArchive::new(cursor).map_err(zip_error)?;
        validate_archive(&mut archive)?;
        Ok(Self {
            archive,
            remaining_archive: MAX_TOTAL_UNCOMPRESSED_BYTES,
            stats: ArchiveStats {
                preflight_count: 1,
                archive_open_count: 1,
                media_decompressed_count: 0,
                media_hashed_count: 0,
                media_inflated_bytes: 0,
            },
        })
    }

    pub fn stats(&self) -> ArchiveStats {
        self.stats
    }

    pub fn read_parts(&mut self, media_policy: MediaPolicy) -> Result<DocxParts, DocsightError> {
        require_part(&mut self.archive, "[Content_Types].xml")?;
        let document = read_xml_part(
            &mut self.archive,
            "word/document.xml",
            &mut self.remaining_archive,
        )?
        .ok_or_else(|| DocsightError::MalformedDocument {
            message: "required OOXML part is missing: word/document.xml".to_owned(),
        })?;
        let styles = read_xml_part(
            &mut self.archive,
            "word/styles.xml",
            &mut self.remaining_archive,
        )?;
        let numbering = read_xml_part(
            &mut self.archive,
            "word/numbering.xml",
            &mut self.remaining_archive,
        )?;
        let settings = read_xml_part(
            &mut self.archive,
            "word/settings.xml",
            &mut self.remaining_archive,
        )?;
        let rels = read_xml_part(
            &mut self.archive,
            "word/_rels/document.xml.rels",
            &mut self.remaining_archive,
        )?;
        let footnotes = read_xml_part(
            &mut self.archive,
            "word/footnotes.xml",
            &mut self.remaining_archive,
        )?;
        let endnotes = read_xml_part(
            &mut self.archive,
            "word/endnotes.xml",
            &mut self.remaining_archive,
        )?;
        let comments = read_xml_part(
            &mut self.archive,
            "word/comments.xml",
            &mut self.remaining_archive,
        )?;
        let core_properties = read_xml_part(
            &mut self.archive,
            "docProps/core.xml",
            &mut self.remaining_archive,
        )?;
        let extended_properties = read_xml_part(
            &mut self.archive,
            "docProps/app.xml",
            &mut self.remaining_archive,
        )?;

        let mut header_names = Vec::new();
        let mut footer_names = Vec::new();
        let mut binary_entries = Vec::new();
        let mut inert_names = Vec::new();
        for index in 0..self.archive.len() {
            let file = self.archive.by_index(index).map_err(zip_error)?;
            let name = file.name();
            if name.starts_with("word/header") && name.ends_with(".xml") {
                header_names.push(name.to_owned());
            } else if name.starts_with("word/footer") && name.ends_with(".xml") {
                footer_names.push(name.to_owned());
            }
            if !file.is_dir() {
                if name.starts_with("word/media/") || name.starts_with("media/") {
                    binary_entries.push((name.to_owned(), file.compressed_size(), file.size()));
                }
                if is_inert_part(name) {
                    inert_names.push(name.to_owned());
                }
            }
        }

        let mut headers = Vec::new();
        for name in header_names {
            if let Some(text) =
                read_xml_part(&mut self.archive, &name, &mut self.remaining_archive)?
            {
                headers.push((name, text));
            }
        }

        let mut footers = Vec::new();
        for name in footer_names {
            if let Some(text) =
                read_xml_part(&mut self.archive, &name, &mut self.remaining_archive)?
            {
                footers.push((name, text));
            }
        }

        binary_entries.sort_by(|left, right| left.0.cmp(&right.0));
        let mut media_paths = BTreeSet::new();
        let mut media_metadata = BTreeMap::new();
        let mut binary_part_digests = BTreeMap::new();
        let mut binary_part_formats = BTreeMap::new();
        for (name, compressed_size_bytes, declared_size_bytes) in binary_entries {
            media_paths.insert(name.clone());
            match media_policy {
                MediaPolicy::Skip => {}
                MediaPolicy::MetadataOnly => {
                    if declared_size_bytes > MAX_BINARY_PART_BYTES {
                        return Err(resource_limit(
                            "binary OOXML part size",
                            MAX_BINARY_PART_BYTES,
                        ));
                    }
                    let format = detect_image_format_from_name(&name).to_owned();
                    media_metadata.insert(
                        name.clone(),
                        MediaPartMetadata {
                            path: name,
                            format,
                            compressed_size_bytes,
                            declared_size_bytes,
                        },
                    );
                }
                MediaPolicy::HashAndLoad => {
                    let streamed = stream_hash_part(
                        &mut self.archive,
                        &name,
                        "binary OOXML part size",
                        MAX_BINARY_PART_BYTES,
                        &mut self.remaining_archive,
                        true,
                    )?;
                    self.stats.media_decompressed_count =
                        self.stats.media_decompressed_count.saturating_add(1);
                    self.stats.media_hashed_count = self.stats.media_hashed_count.saturating_add(1);
                    self.stats.media_inflated_bytes = self
                        .stats
                        .media_inflated_bytes
                        .saturating_add(streamed.size_bytes);
                    let format = streamed.image_format.to_owned();
                    media_metadata.insert(
                        name.clone(),
                        MediaPartMetadata {
                            path: name.clone(),
                            format: format.clone(),
                            compressed_size_bytes,
                            declared_size_bytes,
                        },
                    );
                    binary_part_formats.insert(name.clone(), format);
                    binary_part_digests.insert(name, streamed.sha256);
                }
            }
        }
        inert_names.sort();
        let mut inert_part_digests = BTreeMap::new();
        for name in inert_names {
            let (digest, _) =
                hash_binary_part(&mut self.archive, &name, &mut self.remaining_archive)?;
            inert_part_digests.insert(name, digest);
        }

        Ok(DocxParts {
            document,
            styles,
            numbering,
            settings,
            rels,
            headers,
            footers,
            footnotes,
            endnotes,
            comments,
            core_properties,
            extended_properties,
            media_paths,
            media_metadata,
            binary_part_digests,
            binary_part_formats,
            inert_part_digests,
        })
    }

    pub fn read_media_part(&mut self, name: &str) -> Result<Option<Vec<u8>>, DocsightError> {
        let file = match self.archive.by_name(name) {
            Ok(file) => file,
            Err(zip::result::ZipError::FileNotFound) => return Ok(None),
            Err(error) => return Err(zip_error(error)),
        };
        let declared_size = file.size();
        let compressed_size = file.compressed_size();
        if declared_size > MAX_BINARY_PART_BYTES {
            return Err(resource_limit(
                "binary OOXML part size",
                MAX_BINARY_PART_BYTES,
            ));
        }
        let mut reader = RatioCheckedReader::new(
            file,
            compressed_size,
            "binary OOXML part size",
            MAX_BINARY_PART_BYTES,
            MAX_TOTAL_UNCOMPRESSED_BYTES,
        )?;
        let mut content = Vec::new();
        if let Err(error) = reader.read_to_end(&mut content) {
            if let Some(limit_error) = reader.take_limit_error() {
                return Err(limit_error);
            }
            return Err(DocsightError::MalformedDocument {
                message: format!("failed to read OOXML binary part {name}: {error}"),
            });
        }
        if reader.inflated_bytes != declared_size {
            return Err(archive_metadata_error(
                "entry uncompressed size does not match central directory",
            ));
        }
        self.stats.media_decompressed_count = self.stats.media_decompressed_count.saturating_add(1);
        self.stats.media_inflated_bytes = self
            .stats
            .media_inflated_bytes
            .saturating_add(reader.inflated_bytes);
        Ok(Some(content))
    }
}

pub struct DocxParts {
    pub document: String,
    pub styles: Option<String>,
    pub numbering: Option<String>,
    pub settings: Option<String>,
    pub rels: Option<String>,
    pub headers: Vec<(String, String)>,
    pub footers: Vec<(String, String)>,
    pub footnotes: Option<String>,
    pub endnotes: Option<String>,
    pub comments: Option<String>,
    pub core_properties: Option<String>,
    pub extended_properties: Option<String>,
    pub media_paths: BTreeSet<String>,
    pub media_metadata: BTreeMap<String, MediaPartMetadata>,
    pub binary_part_digests: BTreeMap<String, String>,
    pub binary_part_formats: BTreeMap<String, String>,
    pub inert_part_digests: BTreeMap<String, String>,
}

pub fn inspect_opc_parts(bytes: &[u8]) -> Result<BTreeMap<String, OpcPartDigest>, DocsightError> {
    let mut docx = DocxArchive::open(bytes)?;
    let mut names = Vec::with_capacity(docx.archive.len());
    for index in 0..docx.archive.len() {
        let file = docx.archive.by_index(index).map_err(zip_error)?;
        if !file.is_dir() {
            names.push(file.name().to_owned());
        }
    }
    names.sort();
    let mut parts = BTreeMap::new();
    for name in names {
        let (part_resource, part_limit) = if is_xml_part_name(&name) {
            ("XML part size", MAX_XML_PART_BYTES)
        } else {
            ("binary OOXML part size", MAX_BINARY_PART_BYTES)
        };
        let streamed = stream_hash_part(
            &mut docx.archive,
            &name,
            part_resource,
            part_limit,
            &mut docx.remaining_archive,
            false,
        )?;
        parts.insert(
            name,
            OpcPartDigest {
                size_bytes: streamed.size_bytes,
                sha256: streamed.sha256,
            },
        );
    }
    Ok(parts)
}

fn preflight_archive(bytes: &[u8]) -> Result<(), DocsightError> {
    let end_record = find_end_of_central_directory(bytes)?;
    let disk = read_u16(bytes, end_record + 4)?;
    let central_disk = read_u16(bytes, end_record + 6)?;
    let disk_entries = read_u16(bytes, end_record + 8)?;
    let total_entries = read_u16(bytes, end_record + 10)?;
    if disk != 0 || central_disk != 0 || disk_entries != total_entries {
        return Err(archive_metadata_error(
            "multi-disk OPC packages are unsupported",
        ));
    }
    if usize::from(total_entries) > MAX_PACKAGE_ENTRIES {
        return Err(resource_limit(
            "package entry count",
            MAX_PACKAGE_ENTRIES as u64,
        ));
    }
    let central_size = usize::try_from(read_u32(bytes, end_record + 12)?)
        .map_err(|_| archive_metadata_error("central directory size overflow"))?;
    let central_offset = usize::try_from(read_u32(bytes, end_record + 16)?)
        .map_err(|_| archive_metadata_error("central directory offset overflow"))?;
    let central_end = central_offset
        .checked_add(central_size)
        .ok_or_else(|| archive_metadata_error("central directory range overflow"))?;
    if central_end != end_record {
        return Err(archive_metadata_error(
            "central directory range does not end at its terminal record",
        ));
    }

    let mut cursor = central_offset;
    let mut total_uncompressed = 0_u64;
    for _ in 0..total_entries {
        let fixed_end = cursor
            .checked_add(CENTRAL_DIRECTORY_HEADER_BYTES)
            .ok_or_else(|| archive_metadata_error("central directory entry range overflow"))?;
        let fixed = bytes
            .get(cursor..fixed_end)
            .ok_or_else(|| archive_metadata_error("truncated central directory entry"))?;
        if fixed.get(..4) != Some(b"PK\x01\x02") {
            return Err(archive_metadata_error(
                "invalid central directory entry signature",
            ));
        }
        let flags = read_u16(bytes, cursor + 8)?;
        let compressed = u64::from(read_u32(bytes, cursor + 20)?);
        let uncompressed = u64::from(read_u32(bytes, cursor + 24)?);
        let name_length = usize::from(read_u16(bytes, cursor + 28)?);
        let extra_length = usize::from(read_u16(bytes, cursor + 30)?);
        let comment_length = usize::from(read_u16(bytes, cursor + 32)?);
        let start_disk = read_u16(bytes, cursor + 34)?;
        let local_offset = read_u32(bytes, cursor + 42)?;
        if compressed == u64::from(u32::MAX)
            || uncompressed == u64::from(u32::MAX)
            || local_offset == u32::MAX
        {
            return Err(archive_metadata_error(
                "ZIP64 OPC package metadata is unsupported",
            ));
        }
        if start_disk != 0 {
            return Err(archive_metadata_error(
                "multi-disk OPC package entry is unsupported",
            ));
        }
        validate_local_file_header(
            bytes,
            central_offset,
            local_offset,
            flags,
            compressed,
            uncompressed,
        )?;
        let ratio_limit = compressed
            .checked_mul(MAX_COMPRESSION_RATIO)
            .ok_or_else(|| resource_limit("package compression ratio", MAX_COMPRESSION_RATIO))?;
        if uncompressed > 0 && (compressed == 0 || uncompressed > ratio_limit) {
            return Err(resource_limit(
                "package compression ratio",
                MAX_COMPRESSION_RATIO,
            ));
        }
        total_uncompressed = total_uncompressed
            .checked_add(uncompressed)
            .ok_or_else(|| {
                resource_limit("package uncompressed size", MAX_TOTAL_UNCOMPRESSED_BYTES)
            })?;
        if total_uncompressed > MAX_TOTAL_UNCOMPRESSED_BYTES {
            return Err(resource_limit(
                "package uncompressed size",
                MAX_TOTAL_UNCOMPRESSED_BYTES,
            ));
        }
        cursor = fixed_end
            .checked_add(name_length)
            .and_then(|value| value.checked_add(extra_length))
            .and_then(|value| value.checked_add(comment_length))
            .ok_or_else(|| archive_metadata_error("central directory entry range overflow"))?;
        if cursor > central_end {
            return Err(archive_metadata_error(
                "central directory entry exceeds its declared range",
            ));
        }
    }
    if cursor != central_end {
        return Err(archive_metadata_error(
            "central directory entry count does not match its declared range",
        ));
    }
    Ok(())
}

fn find_end_of_central_directory(bytes: &[u8]) -> Result<usize, DocsightError> {
    if bytes.len() < END_OF_CENTRAL_DIRECTORY_BYTES {
        return Err(archive_metadata_error(
            "end of central directory record is missing",
        ));
    }
    let last_start = bytes.len() - END_OF_CENTRAL_DIRECTORY_BYTES;
    let first_start = bytes
        .len()
        .saturating_sub(END_OF_CENTRAL_DIRECTORY_BYTES + usize::from(u16::MAX));
    for offset in (first_start..=last_start).rev() {
        if bytes.get(offset..offset + 4) != Some(b"PK\x05\x06") {
            continue;
        }
        let comment_length = usize::from(read_u16(bytes, offset + 20)?);
        let record_end = offset
            .checked_add(END_OF_CENTRAL_DIRECTORY_BYTES)
            .and_then(|value| value.checked_add(comment_length))
            .ok_or_else(|| archive_metadata_error("end record range overflow"))?;
        if record_end == bytes.len() {
            return Ok(offset);
        }
    }
    Err(archive_metadata_error(
        "valid end of central directory record is missing",
    ))
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, DocsightError> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| archive_metadata_error("ZIP metadata offset overflow"))?;
    let value = bytes
        .get(offset..end)
        .ok_or_else(|| archive_metadata_error("truncated ZIP metadata"))?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, DocsightError> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| archive_metadata_error("ZIP metadata offset overflow"))?;
    let value = bytes
        .get(offset..end)
        .ok_or_else(|| archive_metadata_error("truncated ZIP metadata"))?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn archive_metadata_error(message: &str) -> DocsightError {
    DocsightError::MalformedDocument {
        message: format!("invalid OPC package: {message}"),
    }
}

fn validate_local_file_header(
    bytes: &[u8],
    central_offset: usize,
    local_offset: u32,
    central_flags: u16,
    central_compressed: u64,
    central_uncompressed: u64,
) -> Result<(), DocsightError> {
    let offset = usize::try_from(local_offset)
        .map_err(|_| archive_metadata_error("local file header offset overflow"))?;
    let fixed_end = offset
        .checked_add(LOCAL_FILE_HEADER_BYTES)
        .ok_or_else(|| archive_metadata_error("local file header range overflow"))?;
    if fixed_end > central_offset {
        return Err(archive_metadata_error(
            "local file header exceeds central directory offset",
        ));
    }
    let header = bytes
        .get(offset..fixed_end)
        .ok_or_else(|| archive_metadata_error("truncated local file header"))?;
    if header.get(..4) != Some(b"PK\x03\x04") {
        return Err(archive_metadata_error(
            "invalid local file header signature",
        ));
    }
    let local_flags = read_u16(bytes, offset + 6)?;
    let local_compressed = u64::from(read_u32(bytes, offset + 18)?);
    let local_uncompressed = u64::from(read_u32(bytes, offset + 22)?);
    let name_length = usize::from(read_u16(bytes, offset + 26)?);
    let extra_length = usize::from(read_u16(bytes, offset + 28)?);
    let data_start = fixed_end
        .checked_add(name_length)
        .and_then(|value| value.checked_add(extra_length))
        .ok_or_else(|| archive_metadata_error("local file header range overflow"))?;
    let compressed_usize = usize::try_from(central_compressed)
        .map_err(|_| archive_metadata_error("compressed entry size overflow"))?;
    let data_end = data_start
        .checked_add(compressed_usize)
        .ok_or_else(|| archive_metadata_error("local entry range overflow"))?;
    if data_end > central_offset {
        return Err(archive_metadata_error(
            "compressed entry data exceeds central directory offset",
        ));
    }
    if (central_flags & DATA_DESCRIPTOR_FLAG) == 0
        && (local_flags & DATA_DESCRIPTOR_FLAG) == 0
        && (local_compressed != central_compressed || local_uncompressed != central_uncompressed)
    {
        return Err(archive_metadata_error(
            "local file header sizes do not match central directory",
        ));
    }
    Ok(())
}

fn is_xml_part_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".xml") || lower.ends_with(".rels")
}

fn is_inert_part(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "word/vbaproject.bin"
        || lower == "word/vbadata.xml"
        || lower.starts_with("word/embeddings/")
        || lower.starts_with("word/activex/")
}

pub fn read_media_part(bytes: &[u8], name: &str) -> Result<Option<Vec<u8>>, DocsightError> {
    DocxArchive::open(bytes)?.read_media_part(name)
}

fn detect_image_format_from_name(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "jpeg"
    } else if lower.ends_with(".gif") {
        "gif"
    } else if lower.ends_with(".bmp") {
        "bmp"
    } else if lower.ends_with(".tif") || lower.ends_with(".tiff") {
        "tiff"
    } else if lower.ends_with(".emf") {
        "emf"
    } else if lower.ends_with(".wmf") {
        "wmf"
    } else if lower.ends_with(".svg") {
        "svg"
    } else {
        "unknown"
    }
}

fn detect_image_format(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]) {
        "png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpeg"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "gif"
    } else if bytes.starts_with(b"BM") {
        "bmp"
    } else if bytes.starts_with(&[0x49, 0x49, 0x2A, 0x00])
        || bytes.starts_with(&[0x4D, 0x4D, 0x00, 0x2A])
    {
        "tiff"
    } else if bytes.starts_with(&[0x01, 0x00, 0x00, 0x00]) {
        "emf"
    } else if bytes.starts_with(&[0xD7, 0xCD, 0xC6, 0x9A]) {
        "wmf"
    } else if bytes.starts_with(b"<?xml") || bytes.starts_with(b"<svg") {
        "svg"
    } else {
        "unknown"
    }
}

fn hash_binary_part(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
    remaining_archive: &mut u64,
) -> Result<(String, String), DocsightError> {
    let streamed = stream_hash_part(
        archive,
        name,
        "binary OOXML part size",
        MAX_BINARY_PART_BYTES,
        remaining_archive,
        true,
    )?;
    Ok((streamed.sha256, streamed.image_format.to_owned()))
}

fn stream_hash_part(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
    part_resource: &'static str,
    part_limit: u64,
    remaining_archive: &mut u64,
    detect_format: bool,
) -> Result<StreamedPartDigest, DocsightError> {
    let file = archive.by_name(name).map_err(zip_error)?;
    let declared_size = file.size();
    let compressed_size = file.compressed_size();
    if declared_size > part_limit {
        return Err(resource_limit(part_resource, part_limit));
    }
    if declared_size > *remaining_archive {
        return Err(resource_limit(
            "package uncompressed size",
            MAX_TOTAL_UNCOMPRESSED_BYTES,
        ));
    }
    let mut reader = RatioCheckedReader::new(
        file,
        compressed_size,
        part_resource,
        part_limit,
        *remaining_archive,
    )?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut format = "unknown";
    let mut first_chunk = true;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(read) => read,
            Err(error) => {
                if let Some(limit_error) = reader.take_limit_error() {
                    return Err(limit_error);
                }
                return Err(DocsightError::MalformedDocument {
                    message: format!("failed to read OOXML part {name}: {error}"),
                });
            }
        };
        if read == 0 {
            break;
        }
        if detect_format && first_chunk {
            format = detect_image_format(&buffer[..read]);
            first_chunk = false;
        }
        hasher.update(&buffer[..read]);
    }
    if reader.inflated_bytes != declared_size {
        return Err(archive_metadata_error(
            "entry uncompressed size does not match central directory",
        ));
    }
    *remaining_archive = remaining_archive
        .checked_sub(reader.inflated_bytes)
        .ok_or_else(|| resource_limit("package uncompressed size", MAX_TOTAL_UNCOMPRESSED_BYTES))?;
    let sha256 = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(StreamedPartDigest {
        size_bytes: reader.inflated_bytes,
        sha256,
        image_format: format,
    })
}

fn validate_archive(archive: &mut ZipArchive<Cursor<&[u8]>>) -> Result<(), DocsightError> {
    if archive.len() > MAX_PACKAGE_ENTRIES {
        return Err(resource_limit(
            "package entry count",
            MAX_PACKAGE_ENTRIES as u64,
        ));
    }
    let mut names = BTreeSet::new();
    let mut folded_names = BTreeSet::new();
    let mut total = 0_u64;
    for index in 0..archive.len() {
        let file = archive.by_index(index).map_err(zip_error)?;
        let name = file.name().to_owned();
        let is_dir = file.is_dir();
        validate_part_name(&name, is_dir)?;
        if !names.insert(name.clone()) {
            return Err(DocsightError::MalformedDocument {
                message: format!("duplicate package part: {name}"),
            });
        }
        let folded = case_fold_part_name(&name, is_dir);
        if !folded_names.insert(folded) {
            return Err(DocsightError::MalformedDocument {
                message: format!("case-colliding package part: {name}"),
            });
        }
        let size = file.size();
        let compressed = file.compressed_size();
        let ratio_limit = compressed
            .checked_mul(MAX_COMPRESSION_RATIO)
            .ok_or_else(|| resource_limit("package compression ratio", MAX_COMPRESSION_RATIO))?;
        if size > 0 && (compressed == 0 || size > ratio_limit) {
            return Err(resource_limit(
                "package compression ratio",
                MAX_COMPRESSION_RATIO,
            ));
        }
        total = total.checked_add(size).ok_or_else(|| {
            resource_limit("package uncompressed size", MAX_TOTAL_UNCOMPRESSED_BYTES)
        })?;
        if total > MAX_TOTAL_UNCOMPRESSED_BYTES {
            return Err(resource_limit(
                "package uncompressed size",
                MAX_TOTAL_UNCOMPRESSED_BYTES,
            ));
        }
    }
    Ok(())
}

fn validate_part_name(name: &str, directory: bool) -> Result<(), DocsightError> {
    let normalized = if directory {
        name.strip_suffix('/').unwrap_or(name)
    } else {
        name
    };
    let invalid = normalized.is_empty()
        || normalized.starts_with('/')
        || has_forbidden_path_chars(normalized)
        || contains_encoded_path_syntax(normalized)
        || normalized.split('/').any(path_segment_invalid);
    if invalid {
        return Err(DocsightError::MalformedDocument {
            message: format!("invalid package part path: {name}"),
        });
    }
    Ok(())
}

fn case_fold_part_name(name: &str, directory: bool) -> String {
    let trimmed = if directory {
        name.strip_suffix('/').unwrap_or(name)
    } else {
        name
    };
    let mut folded = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        match ch {
            'ß' | 'ẞ' => folded.push_str("ss"),
            'ς' => folded.push('σ'),
            other => folded.extend(other.to_lowercase()),
        }
    }
    folded
}

pub(crate) fn has_forbidden_path_chars(value: &str) -> bool {
    value.chars().any(|ch| {
        ch.is_control()
            || ch == '\\'
            || ch == ':'
            || is_combining_mark(ch)
            || is_invisible_format_char(ch)
    })
}

fn is_combining_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

fn is_invisible_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

pub(crate) fn contains_encoded_path_syntax(value: &str) -> bool {
    let mut current = value.to_owned();
    loop {
        let bytes = current.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut index = 0_usize;
        let mut changed = false;
        while index < bytes.len() {
            if bytes[index] == b'%'
                && let Some(hi_index) = index.checked_add(1)
                && let Some(lo_index) = index.checked_add(2)
                && let (Some(&hi), Some(&lo)) = (bytes.get(hi_index), bytes.get(lo_index))
                && let (Some(hi_val), Some(lo_val)) = (hex_value(hi), hex_value(lo))
            {
                let byte = (hi_val << 4) | lo_val;
                if byte <= 0x1F || byte == 0x7F || matches!(byte, b'.' | b'/' | b'\\' | b':') {
                    return true;
                }
                decoded.push(byte);
                let Some(next_index) = index.checked_add(3) else {
                    return true;
                };
                index = next_index;
                changed = true;
                continue;
            }
            decoded.push(bytes[index]);
            let Some(next_index) = index.checked_add(1) else {
                return true;
            };
            index = next_index;
        }
        if !changed {
            return false;
        }
        let Ok(next) = String::from_utf8(decoded) else {
            return true;
        };
        if has_forbidden_path_chars(&next) {
            return true;
        }
        current = next;
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn path_segment_invalid(segment: &str) -> bool {
    segment.is_empty() || segment == "." || segment == ".."
}

fn require_part(archive: &mut ZipArchive<Cursor<&[u8]>>, name: &str) -> Result<(), DocsightError> {
    if archive.by_name(name).is_err() {
        return Err(DocsightError::MalformedDocument {
            message: format!("required OOXML part is missing: {name}"),
        });
    }
    Ok(())
}

fn read_xml_part(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
    remaining_archive: &mut u64,
) -> Result<Option<String>, DocsightError> {
    let file = match archive.by_name(name) {
        Ok(file) => file,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(error) => return Err(zip_error(error)),
    };
    let declared_size = file.size();
    let compressed_size = file.compressed_size();
    if declared_size > MAX_XML_PART_BYTES {
        return Err(resource_limit("XML part size", MAX_XML_PART_BYTES));
    }
    if declared_size > *remaining_archive {
        return Err(resource_limit(
            "package uncompressed size",
            MAX_TOTAL_UNCOMPRESSED_BYTES,
        ));
    }
    let mut reader = RatioCheckedReader::new(
        file,
        compressed_size,
        "XML part size",
        MAX_XML_PART_BYTES,
        *remaining_archive,
    )?;
    let mut bytes = Vec::new();
    if let Err(error) = reader.read_to_end(&mut bytes) {
        if let Some(limit_error) = reader.take_limit_error() {
            return Err(limit_error);
        }
        return Err(DocsightError::MalformedDocument {
            message: format!("failed to read OOXML part {name}: {error}"),
        });
    }
    if reader.inflated_bytes != declared_size {
        return Err(archive_metadata_error(
            "entry uncompressed size does not match central directory",
        ));
    }
    *remaining_archive = remaining_archive
        .checked_sub(reader.inflated_bytes)
        .ok_or_else(|| resource_limit("package uncompressed size", MAX_TOTAL_UNCOMPRESSED_BYTES))?;
    let text = String::from_utf8(bytes).map_err(|error| DocsightError::MalformedDocument {
        message: format!("OOXML part is not UTF-8: {name}: {error}"),
    })?;
    crate::xml_stream::validate_xml(&text)?;
    Ok(Some(text))
}

fn resource_limit(resource: &str, limit: u64) -> DocsightError {
    DocsightError::ResourceLimit {
        resource: resource.to_owned(),
        limit,
    }
}

fn zip_error(error: zip::result::ZipError) -> DocsightError {
    DocsightError::MalformedDocument {
        message: format!("invalid OPC package: {error}"),
    }
}

#[cfg(test)]
mod ratio_reader_tests {
    use super::{MAX_COMPRESSION_RATIO, MAX_TOTAL_UNCOMPRESSED_BYTES, RatioCheckedReader};
    use docsight_core::DocsightError;
    use std::io::{Cursor, Read};

    #[test]
    fn enforces_exact_ratio_boundary_and_zero_compressed_size()
    -> Result<(), Box<dyn std::error::Error>> {
        let exact_len = usize::try_from(MAX_COMPRESSION_RATIO)?;
        let exact_data = vec![b'x'; exact_len];
        let mut exact_reader = RatioCheckedReader::new(
            Cursor::new(&exact_data),
            1,
            "XML part size",
            MAX_TOTAL_UNCOMPRESSED_BYTES,
            MAX_TOTAL_UNCOMPRESSED_BYTES,
        )?;
        let mut out = Vec::new();
        exact_reader.read_to_end(&mut out)?;
        assert_eq!(out.len(), exact_len);

        let over_data = vec![b'x'; exact_len + 1];
        let mut over_reader = RatioCheckedReader::new(
            Cursor::new(&over_data),
            1,
            "XML part size",
            MAX_TOTAL_UNCOMPRESSED_BYTES,
            MAX_TOTAL_UNCOMPRESSED_BYTES,
        )?;
        let mut over_out = Vec::new();
        assert!(over_reader.read_to_end(&mut over_out).is_err());
        assert!(matches!(
            over_reader.take_limit_error(),
            Some(DocsightError::ResourceLimit { resource, limit })
                if resource == "package compression ratio" && limit == MAX_COMPRESSION_RATIO
        ));

        let mut empty_zero_reader = RatioCheckedReader::new(
            Cursor::new(&[]),
            0,
            "XML part size",
            MAX_TOTAL_UNCOMPRESSED_BYTES,
            MAX_TOTAL_UNCOMPRESSED_BYTES,
        )?;
        let mut empty_out = Vec::new();
        empty_zero_reader.read_to_end(&mut empty_out)?;
        assert!(empty_out.is_empty());

        let mut non_empty_zero_reader = RatioCheckedReader::new(
            Cursor::new(b"x"),
            0,
            "XML part size",
            MAX_TOTAL_UNCOMPRESSED_BYTES,
            MAX_TOTAL_UNCOMPRESSED_BYTES,
        )?;
        let mut non_empty_out = Vec::new();
        assert!(
            non_empty_zero_reader
                .read_to_end(&mut non_empty_out)
                .is_err()
        );
        assert!(matches!(
            non_empty_zero_reader.take_limit_error(),
            Some(DocsightError::ResourceLimit { resource, limit })
                if resource == "package compression ratio" && limit == MAX_COMPRESSION_RATIO
        ));
        Ok(())
    }
}
