use crate::xml_stream::{XmlEvent, XmlReader};
use docsight_core::{
    BufWindowReader, ByteSource, DEFAULT_IO_WINDOW_BYTES, DocsightError, MemByteSource,
    ResourceBudget,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, Read};
use std::sync::Arc;
use zip::ZipArchive;
use zip::read::ZipFile;

pub const MAX_PACKAGE_ENTRIES: usize = docsight_core::DEFAULT_PACKAGE_ENTRIES;
pub const MAX_TOTAL_UNCOMPRESSED_BYTES: u64 = docsight_core::DEFAULT_PACKAGE_UNCOMPRESSED_BYTES;
pub const MAX_XML_PART_BYTES: u64 = docsight_core::DEFAULT_XML_PART_BYTES;
pub const MAX_BINARY_PART_BYTES: u64 = docsight_core::DEFAULT_BINARY_PART_BYTES;
pub const MAX_COMPRESSION_RATIO: u64 = 200;
const CENTRAL_DIRECTORY_HEADER_BYTES: usize = 46;
const LOCAL_FILE_HEADER_BYTES: usize = 30;
const END_OF_CENTRAL_DIRECTORY_BYTES: usize = 22;
const ZIP64_EOCD_FIXED_BYTES: usize = 56;
const ZIP64_EOCD_LOCATOR_BYTES: usize = 20;
const ZIP64_EOCD_SIGNATURE: &[u8; 4] = b"PK\x06\x06";
const ZIP64_EOCD_LOCATOR_SIGNATURE: &[u8; 4] = b"PK\x06\x07";
const ZIP64_EXTRA_FIELD_ID: u16 = 0x0001;
const DATA_DESCRIPTOR_FLAG: u16 = 0x0008;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ArchiveLimits {
    max_package_entries: usize,
    max_total_uncompressed_bytes: u64,
    max_xml_part_bytes: u64,
    max_binary_part_bytes: u64,
}

impl ArchiveLimits {
    fn from_budget(budget: &ResourceBudget) -> Self {
        Self {
            max_package_entries: budget.max_package_entries.unwrap_or(usize::MAX),
            max_total_uncompressed_bytes: budget.max_package_uncompressed_bytes.unwrap_or(u64::MAX),
            max_xml_part_bytes: budget.max_xml_part_bytes.unwrap_or(u64::MAX),
            max_binary_part_bytes: budget.max_binary_part_bytes.unwrap_or(u64::MAX),
        }
    }
}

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

pub(crate) struct RatioCheckedReader<R> {
    inner: R,
    ratio_limit: u64,
    part_resource: &'static str,
    part_limit: u64,
    remaining_archive: u64,
    archive_limit: u64,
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
        archive_limit: u64,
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
            archive_limit,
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
                self.archive_limit,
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

struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R> HashingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn finish(self) -> (R, String) {
        let sha256 = self
            .hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        (self.inner, sha256)
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        if read > 0 {
            self.hasher.update(&buf[..read]);
        }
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
pub struct MediaHandle {
    pub path: String,
    pub format: String,
    pub compressed_size_bytes: u64,
    pub declared_size_bytes: u64,
    pub sha256: Option<String>,
}

pub struct MediaPartReader<'a> {
    name: String,
    declared_size: u64,
    compressed_size: u64,
    reader: RatioCheckedReader<ZipFile<'a, BufWindowReader>>,
    stats: &'a mut ArchiveStats,
    remaining_archive: &'a mut u64,
    counted: bool,
}

impl<'a> MediaPartReader<'a> {
    pub fn declared_size_bytes(&self) -> u64 {
        self.declared_size
    }

    pub fn compressed_size_bytes(&self) -> u64 {
        self.compressed_size
    }

    pub fn finish(mut self) -> Result<u64, DocsightError> {
        if self.reader.inflated_bytes != self.declared_size {
            return Err(archive_metadata_error(
                "entry uncompressed size does not match central directory",
            ));
        }
        if !self.counted {
            self.stats.media_decompressed_count =
                self.stats.media_decompressed_count.saturating_add(1);
            self.stats.media_inflated_bytes = self
                .stats
                .media_inflated_bytes
                .saturating_add(self.reader.inflated_bytes);
            *self.remaining_archive = self
                .remaining_archive
                .saturating_sub(self.reader.inflated_bytes);
            self.counted = true;
        }
        Ok(self.reader.inflated_bytes)
    }

    pub fn take_limit_error(&mut self) -> Option<DocsightError> {
        self.reader.take_limit_error()
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Read for MediaPartReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ArchiveStats {
    pub preflight_count: u64,
    pub archive_open_count: u64,
    pub media_decompressed_count: u64,
    pub media_hashed_count: u64,
    pub media_inflated_bytes: u64,
}

pub(crate) type RelMap = BTreeMap<String, (String, String)>;

pub(crate) struct DocxManifest {
    pub document_path: String,
    pub doc_rels: RelMap,
    pub styles_path: Option<String>,
    pub numbering_path: Option<String>,
    pub settings_path: Option<String>,
    pub theme_path: Option<String>,
    pub font_table_path: Option<String>,
    pub footnotes_path: Option<String>,
    pub endnotes_path: Option<String>,
    pub comments_path: Option<String>,
    pub core_path: Option<String>,
    pub extended_path: Option<String>,
    pub custom_path: Option<String>,
    pub header_paths: BTreeSet<String>,
    pub footer_paths: BTreeSet<String>,
    pub part_rels: BTreeMap<String, RelMap>,
    pub custom_xml_digests: BTreeMap<String, String>,
    pub media_paths: BTreeSet<String>,
    pub media_handles: BTreeMap<String, MediaHandle>,
    pub binary_part_digests: BTreeMap<String, String>,
    pub binary_part_formats: BTreeMap<String, String>,
    pub inert_part_digests: BTreeMap<String, String>,
}

pub(crate) struct XmlPart<'a> {
    xml: XmlReader<BufReader<RatioCheckedReader<ZipFile<'a, BufWindowReader>>>>,
    declared_size: u64,
    max_total_uncompressed_bytes: u64,
    remaining_archive: &'a mut u64,
}

impl<'a> XmlPart<'a> {
    pub(crate) fn reader(
        &mut self,
    ) -> &mut XmlReader<BufReader<RatioCheckedReader<ZipFile<'a, BufWindowReader>>>> {
        &mut self.xml
    }

    pub(crate) fn finish_with<T>(
        self,
        result: Result<T, DocsightError>,
    ) -> Result<T, DocsightError> {
        let mut xml = self.xml;
        let validate_rest = match result {
            Ok(value) => xml.finish_validating().map(|()| value),
            Err(error) => Err(error),
        };
        let mut ratio = xml.into_inner().into_inner();
        if let Some(limit_error) = ratio.take_limit_error() {
            return Err(limit_error);
        }
        let value = validate_rest?;
        if ratio.inflated_bytes != self.declared_size {
            return Err(archive_metadata_error(
                "entry uncompressed size does not match central directory",
            ));
        }
        *self.remaining_archive = self
            .remaining_archive
            .checked_sub(ratio.inflated_bytes)
            .ok_or_else(|| {
                resource_limit(
                    "package uncompressed size",
                    self.max_total_uncompressed_bytes,
                )
            })?;
        Ok(value)
    }
}

pub struct DocxArchive {
    archive: ZipArchive<BufWindowReader>,
    limits: ArchiveLimits,
    remaining_archive: u64,
    stats: ArchiveStats,
}

impl DocxArchive {
    pub fn open(bytes: &[u8]) -> Result<Self, DocsightError> {
        Self::open_with_budget(bytes, &ResourceBudget::default())
    }

    pub fn open_with_budget(bytes: &[u8], budget: &ResourceBudget) -> Result<Self, DocsightError> {
        let source: Arc<dyn ByteSource> = Arc::new(MemByteSource::from(bytes));
        Self::open_from_source(source, budget)
    }

    pub fn open_from_source(
        source: Arc<dyn ByteSource>,
        budget: &ResourceBudget,
    ) -> Result<Self, DocsightError> {
        budget.validate()?;
        let limits = ArchiveLimits::from_budget(budget);
        preflight_archive(&*source, limits)?;
        let reader = BufWindowReader::new(source);
        let mut archive = ZipArchive::new(reader).map_err(zip_error)?;
        validate_archive(&mut archive, limits)?;
        Ok(Self {
            archive,
            limits,
            remaining_archive: limits.max_total_uncompressed_bytes,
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

    pub(crate) fn open_xml_part(
        &mut self,
        name: &str,
    ) -> Result<Option<XmlPart<'_>>, DocsightError> {
        let file = match self.archive.by_name(name) {
            Ok(file) => file,
            Err(zip::result::ZipError::FileNotFound) => return Ok(None),
            Err(error) => return Err(zip_error(error)),
        };
        let declared_size = file.size();
        let compressed_size = file.compressed_size();
        if declared_size > self.limits.max_xml_part_bytes {
            return Err(resource_limit(
                "XML part size",
                self.limits.max_xml_part_bytes,
            ));
        }
        if declared_size > self.remaining_archive {
            return Err(resource_limit(
                "package uncompressed size",
                self.limits.max_total_uncompressed_bytes,
            ));
        }
        let ratio = RatioCheckedReader::new(
            file,
            compressed_size,
            "XML part size",
            self.limits.max_xml_part_bytes,
            self.remaining_archive,
            self.limits.max_total_uncompressed_bytes,
        )?;
        let buf_reader = BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, ratio);
        Ok(Some(XmlPart {
            xml: XmlReader::new(buf_reader),
            declared_size,
            max_total_uncompressed_bytes: self.limits.max_total_uncompressed_bytes,
            remaining_archive: &mut self.remaining_archive,
        }))
    }

    pub(crate) fn with_xml_reader<T>(
        &mut self,
        name: &str,
        f: impl FnOnce(
            &mut XmlReader<BufReader<RatioCheckedReader<ZipFile<'_, BufWindowReader>>>>,
        ) -> Result<T, DocsightError>,
    ) -> Result<Option<T>, DocsightError> {
        let Some(mut part) = self.open_xml_part(name)? else {
            return Ok(None);
        };
        let result = f(part.reader());
        part.finish_with(result).map(Some)
    }

    pub(crate) fn read_manifest(
        &mut self,
        media_policy: MediaPolicy,
    ) -> Result<DocxManifest, DocsightError> {
        let content_types = match self.open_xml_part("[Content_Types].xml")? {
            Some(mut part) => {
                let result = parse_content_types(part.reader());
                part.finish_with(result)?
            }
            None => {
                return Err(DocsightError::MalformedDocument {
                    message: "required OOXML part is missing: [Content_Types].xml".to_owned(),
                });
            }
        };

        let package_rels = self
            .with_xml_reader("_rels/.rels", |reader| parse_rel_targets(reader, ""))?
            .unwrap_or_default();

        let document_path = select_single_part(
            &package_rels,
            &content_types,
            &["/officeDocument"],
            &[
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
                "application/vnd.ms-word.document.macroEnabled.main+xml",
            ],
        )
        .ok_or_else(|| DocsightError::MalformedDocument {
            message:
                "required OOXML part is missing: main document relationship or content-type override"
                    .to_owned(),
        })?;
        if self.archive.index_for_name(&document_path).is_none() {
            return Err(DocsightError::MalformedDocument {
                message: format!("required OOXML part is missing: {document_path}"),
            });
        }

        let doc_dir = part_dir(&document_path);
        let doc_rels_path = part_rels_path(&document_path);
        let doc_rels = self
            .with_xml_reader(&doc_rels_path, |reader| {
                crate::parser::parse_relationships_reader(reader, doc_dir)
            })?
            .unwrap_or_default();
        let doc_rel_targets: Vec<(String, String)> = doc_rels
            .values()
            .filter_map(|(rel_type, target)| {
                if target.contains("://") || target.starts_with("mailto:") {
                    return None;
                }
                let normalized = crate::parser::normalize_internal_target(doc_dir, target)?;
                Some((rel_type.clone(), normalized))
            })
            .collect();

        let styles_path = select_single_part(
            &doc_rel_targets,
            &content_types,
            &["/styles"],
            &["application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"],
        );
        let numbering_path = select_single_part(
            &doc_rel_targets,
            &content_types,
            &["/numbering"],
            &["application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml"],
        );
        let settings_path = select_single_part(
            &doc_rel_targets,
            &content_types,
            &["/settings"],
            &["application/vnd.openxmlformats-officedocument.wordprocessingml.settings+xml"],
        );
        let theme_path = select_single_part(
            &doc_rel_targets,
            &content_types,
            &["/theme"],
            &["application/vnd.openxmlformats-officedocument.theme+xml"],
        );
        let font_table_path = select_single_part(
            &doc_rel_targets,
            &content_types,
            &["/fontTable"],
            &["application/vnd.openxmlformats-officedocument.wordprocessingml.fontTable+xml"],
        );
        let footnotes_path = select_single_part(
            &doc_rel_targets,
            &content_types,
            &["/footnotes"],
            &["application/vnd.openxmlformats-officedocument.wordprocessingml.footnotes+xml"],
        );
        let endnotes_path = select_single_part(
            &doc_rel_targets,
            &content_types,
            &["/endnotes"],
            &["application/vnd.openxmlformats-officedocument.wordprocessingml.endnotes+xml"],
        );
        let comments_path = select_single_part(
            &doc_rel_targets,
            &content_types,
            &["/comments"],
            &["application/vnd.openxmlformats-officedocument.wordprocessingml.comments+xml"],
        );
        let core_path = select_single_part(
            &package_rels,
            &content_types,
            &["/metadata/core-properties"],
            &["application/vnd.openxmlformats-package.core-properties+xml"],
        );
        let extended_path = select_single_part(
            &package_rels,
            &content_types,
            &["/extended-properties"],
            &["application/vnd.openxmlformats-officedocument.extended-properties+xml"],
        );
        let custom_path = select_single_part(
            &package_rels,
            &content_types,
            &["/custom-properties"],
            &["application/vnd.openxmlformats-officedocument.custom-properties+xml"],
        );

        let header_paths: BTreeSet<String> = collect_parts(
            &doc_rel_targets,
            &content_types,
            "/header",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.header+xml",
        )
        .into_iter()
        .filter(|name| self.archive.index_for_name(name).is_some())
        .collect();
        let footer_paths: BTreeSet<String> = collect_parts(
            &doc_rel_targets,
            &content_types,
            "/footer",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.footer+xml",
        )
        .into_iter()
        .filter(|name| self.archive.index_for_name(name).is_some())
        .collect();

        let mut part_rels: BTreeMap<String, RelMap> = BTreeMap::new();
        let mut referenced_images = BTreeSet::new();
        for (rel_type, target) in &doc_rel_targets {
            if rel_type.ends_with("/image") {
                referenced_images.insert(target.clone());
            }
        }
        for owner in header_paths
            .iter()
            .chain(footer_paths.iter())
            .chain(footnotes_path.iter())
            .chain(endnotes_path.iter())
            .chain(comments_path.iter())
        {
            let owner_dir = part_dir(owner);
            let rel_path = part_rels_path(owner);
            if let Some(rels) = self.with_xml_reader(&rel_path, |reader| {
                crate::parser::parse_relationships_reader(reader, owner_dir)
            })? {
                for (rel_type, target) in rels.values() {
                    if rel_type.ends_with("/image")
                        && !target.contains("://")
                        && !target.starts_with("mailto:")
                        && let Some(normalized) =
                            crate::parser::normalize_internal_target(owner_dir, target)
                    {
                        referenced_images.insert(normalized);
                    }
                }
                part_rels.insert(owner.clone(), rels);
            }
        }

        let mut custom_xml_names = BTreeSet::new();
        for (rel_type, target) in &doc_rel_targets {
            if rel_type.ends_with("/customXml") {
                custom_xml_names.insert(target.clone());
            }
        }
        for part in content_types.overrides.keys() {
            if part.starts_with("customXml/") && part.to_ascii_lowercase().ends_with(".xml") {
                custom_xml_names.insert(part.clone());
            }
        }
        let mut custom_xml_digests = BTreeMap::new();
        for name in custom_xml_names {
            if let Some(sha256) = stream_validate_and_hash_xml(
                &mut self.archive,
                &name,
                self.limits,
                &mut self.remaining_archive,
            )? {
                custom_xml_digests.insert(name, sha256);
            }
        }

        let (
            media_paths,
            media_handles,
            binary_part_digests,
            binary_part_formats,
            inert_part_digests,
        ) = self.collect_binary_and_inert(&content_types, &referenced_images, media_policy)?;

        Ok(DocxManifest {
            document_path,
            doc_rels,
            styles_path,
            numbering_path,
            settings_path,
            theme_path,
            font_table_path,
            footnotes_path,
            endnotes_path,
            comments_path,
            core_path,
            extended_path,
            custom_path,
            header_paths,
            footer_paths,
            part_rels,
            custom_xml_digests,
            media_paths,
            media_handles,
            binary_part_digests,
            binary_part_formats,
            inert_part_digests,
        })
    }

    pub fn read_media_handles(
        &mut self,
        media_policy: MediaPolicy,
    ) -> Result<BTreeMap<String, MediaHandle>, DocsightError> {
        Ok(self.read_manifest(media_policy)?.media_handles)
    }

    pub fn open_media_handle(
        &mut self,
        handle: &MediaHandle,
    ) -> Result<Option<MediaPartReader<'_>>, DocsightError> {
        self.open_media_part(&handle.path)
    }

    #[allow(clippy::type_complexity)]
    fn collect_binary_and_inert(
        &mut self,
        content_types: &ContentTypes,
        referenced_images: &BTreeSet<String>,
        media_policy: MediaPolicy,
    ) -> Result<
        (
            BTreeSet<String>,
            BTreeMap<String, MediaHandle>,
            BTreeMap<String, String>,
            BTreeMap<String, String>,
            BTreeMap<String, String>,
        ),
        DocsightError,
    > {
        let mut binary_entries = Vec::new();
        let mut inert_names = Vec::new();
        for index in 0..self.archive.len() {
            let file = self.archive.by_index(index).map_err(zip_error)?;
            let name = file.name();
            if !file.is_dir() {
                let declared_image = content_types
                    .content_type_for(name)
                    .is_some_and(|ct| ct.starts_with("image/"));
                if name.starts_with("word/media/")
                    || name.starts_with("media/")
                    || declared_image
                    || referenced_images.contains(name)
                {
                    binary_entries.push((name.to_owned(), file.compressed_size(), file.size()));
                }
                if is_inert_part(name) {
                    inert_names.push(name.to_owned());
                }
            }
        }

        binary_entries.sort_by(|left, right| left.0.cmp(&right.0));
        let mut media_paths = BTreeSet::new();
        let mut media_handles = BTreeMap::new();
        let mut binary_part_digests = BTreeMap::new();
        let mut binary_part_formats = BTreeMap::new();
        for (name, compressed_size_bytes, declared_size_bytes) in binary_entries {
            media_paths.insert(name.clone());
            match media_policy {
                MediaPolicy::Skip => {
                    let format = detect_image_format_from_name(&name).to_owned();
                    media_handles.insert(
                        name.clone(),
                        MediaHandle {
                            path: name,
                            format,
                            compressed_size_bytes,
                            declared_size_bytes,
                            sha256: None,
                        },
                    );
                }
                MediaPolicy::MetadataOnly => {
                    if declared_size_bytes > self.limits.max_binary_part_bytes {
                        return Err(resource_limit(
                            "binary OOXML part size",
                            self.limits.max_binary_part_bytes,
                        ));
                    }
                    let format = detect_image_format_from_name(&name).to_owned();
                    media_handles.insert(
                        name.clone(),
                        MediaHandle {
                            path: name,
                            format,
                            compressed_size_bytes,
                            declared_size_bytes,
                            sha256: None,
                        },
                    );
                }
                MediaPolicy::HashAndLoad => {
                    let streamed = stream_hash_part(
                        &mut self.archive,
                        &name,
                        "binary OOXML part size",
                        self.limits.max_binary_part_bytes,
                        self.limits.max_total_uncompressed_bytes,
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
                    media_handles.insert(
                        name.clone(),
                        MediaHandle {
                            path: name.clone(),
                            format: format.clone(),
                            compressed_size_bytes,
                            declared_size_bytes,
                            sha256: Some(streamed.sha256.clone()),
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
            let (digest, _) = hash_binary_part(
                &mut self.archive,
                &name,
                self.limits,
                &mut self.remaining_archive,
            )?;
            inert_part_digests.insert(name, digest);
        }
        Ok((
            media_paths,
            media_handles,
            binary_part_digests,
            binary_part_formats,
            inert_part_digests,
        ))
    }

    pub fn open_media_part(
        &mut self,
        name: &str,
    ) -> Result<Option<MediaPartReader<'_>>, DocsightError> {
        let file = match self.archive.by_name(name) {
            Ok(file) => file,
            Err(zip::result::ZipError::FileNotFound) => return Ok(None),
            Err(error) => return Err(zip_error(error)),
        };
        let declared_size = file.size();
        let compressed_size = file.compressed_size();
        if declared_size > self.limits.max_binary_part_bytes {
            return Err(resource_limit(
                "binary OOXML part size",
                self.limits.max_binary_part_bytes,
            ));
        }
        if declared_size > self.remaining_archive {
            return Err(resource_limit(
                "package uncompressed size",
                self.limits.max_total_uncompressed_bytes,
            ));
        }
        let reader = RatioCheckedReader::new(
            file,
            compressed_size,
            "binary OOXML part size",
            self.limits.max_binary_part_bytes,
            self.remaining_archive,
            self.limits.max_total_uncompressed_bytes,
        )?;
        Ok(Some(MediaPartReader {
            name: name.to_owned(),
            declared_size,
            compressed_size,
            reader,
            stats: &mut self.stats,
            remaining_archive: &mut self.remaining_archive,
            counted: false,
        }))
    }

    pub fn hash_and_read_media_part(
        &mut self,
        name: &str,
    ) -> Result<Option<(Vec<u8>, String, String)>, DocsightError> {
        let Some(mut reader) = self.open_media_part(name)? else {
            return Ok(None);
        };
        let mut hasher = Sha256::new();
        let mut content = Vec::new();
        let mut buf = [0_u8; DEFAULT_IO_WINDOW_BYTES];
        let mut format = "unknown";
        let mut first_chunk = true;
        loop {
            let read = match reader.read(&mut buf) {
                Ok(read) => read,
                Err(error) => {
                    if let Some(limit_error) = reader.take_limit_error() {
                        return Err(limit_error);
                    }
                    return Err(DocsightError::MalformedDocument {
                        message: format!("failed to read OOXML binary part {name}: {error}"),
                    });
                }
            };
            if read == 0 {
                break;
            }
            if first_chunk {
                format = detect_image_format(&buf[..read]);
                first_chunk = false;
            }
            hasher.update(&buf[..read]);
            content.extend_from_slice(&buf[..read]);
        }
        reader.finish()?;
        self.stats.media_hashed_count = self.stats.media_hashed_count.saturating_add(1);
        let sha256 = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Some((content, sha256, format.to_owned())))
    }

    pub fn read_media_part(&mut self, name: &str) -> Result<Option<Vec<u8>>, DocsightError> {
        let Some(mut reader) = self.open_media_part(name)? else {
            return Ok(None);
        };
        let mut content = Vec::new();
        if let Err(error) = reader.read_to_end(&mut content) {
            if let Some(limit_error) = reader.take_limit_error() {
                return Err(limit_error);
            }
            return Err(DocsightError::MalformedDocument {
                message: format!("failed to read OOXML binary part {name}: {error}"),
            });
        }
        reader.finish()?;
        Ok(Some(content))
    }
}

pub fn inspect_opc_parts(bytes: &[u8]) -> Result<BTreeMap<String, OpcPartDigest>, DocsightError> {
    inspect_opc_parts_with_budget(bytes, &ResourceBudget::default())
}

pub fn inspect_opc_parts_with_budget(
    bytes: &[u8],
    budget: &ResourceBudget,
) -> Result<BTreeMap<String, OpcPartDigest>, DocsightError> {
    let source: Arc<dyn ByteSource> = Arc::new(MemByteSource::from(bytes));
    inspect_opc_parts_from_source(source, budget)
}

pub fn inspect_opc_parts_from_source(
    source: Arc<dyn ByteSource>,
    budget: &ResourceBudget,
) -> Result<BTreeMap<String, OpcPartDigest>, DocsightError> {
    let mut docx = DocxArchive::open_from_source(source, budget)?;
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
            ("XML part size", docx.limits.max_xml_part_bytes)
        } else {
            ("binary OOXML part size", docx.limits.max_binary_part_bytes)
        };
        let streamed = stream_hash_part(
            &mut docx.archive,
            &name,
            part_resource,
            part_limit,
            docx.limits.max_total_uncompressed_bytes,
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

fn preflight_archive(source: &dyn ByteSource, limits: ArchiveLimits) -> Result<(), DocsightError> {
    let end_record = find_end_of_central_directory(source)?;
    let (central_offset, central_end, total_entries) =
        resolve_central_directory(source, end_record, limits.max_package_entries)?;

    let mut cursor = central_offset;
    let mut total_uncompressed = 0_u64;
    let mut fixed = [0_u8; CENTRAL_DIRECTORY_HEADER_BYTES];
    let mut extra_buf = Vec::new();
    for _ in 0..total_entries {
        let fixed_end = cursor
            .checked_add(CENTRAL_DIRECTORY_HEADER_BYTES as u64)
            .ok_or_else(|| archive_metadata_error("central directory entry range overflow"))?;
        if fixed_end > central_end {
            return Err(archive_metadata_error("truncated central directory entry"));
        }
        read_exact_src(
            source,
            cursor,
            &mut fixed,
            "truncated central directory entry",
        )?;
        if &fixed[..4] != b"PK\x01\x02" {
            return Err(archive_metadata_error(
                "invalid central directory entry signature",
            ));
        }
        let flags = u16::from_le_bytes([fixed[8], fixed[9]]);
        let compressed_32 = u32::from_le_bytes([fixed[20], fixed[21], fixed[22], fixed[23]]);
        let uncompressed_32 = u32::from_le_bytes([fixed[24], fixed[25], fixed[26], fixed[27]]);
        let name_length = u64::from(u16::from_le_bytes([fixed[28], fixed[29]]));
        let extra_length = usize::from(u16::from_le_bytes([fixed[30], fixed[31]]));
        let comment_length = u64::from(u16::from_le_bytes([fixed[32], fixed[33]]));
        let start_disk_16 = u16::from_le_bytes([fixed[34], fixed[35]]);
        let local_offset_32 = u32::from_le_bytes([fixed[42], fixed[43], fixed[44], fixed[45]]);
        let extra_start = fixed_end
            .checked_add(name_length)
            .ok_or_else(|| archive_metadata_error("central directory entry range overflow"))?;
        let extra_end = extra_start
            .checked_add(extra_length as u64)
            .ok_or_else(|| {
                archive_metadata_error("central directory extra field range overflow")
            })?;
        let entry_end = extra_end
            .checked_add(comment_length)
            .ok_or_else(|| archive_metadata_error("central directory entry range overflow"))?;
        if entry_end > central_end {
            return Err(archive_metadata_error(
                "central directory entry exceeds its declared range",
            ));
        }
        extra_buf.resize(extra_length, 0);
        if extra_length > 0 {
            read_exact_src(
                source,
                extra_start,
                &mut extra_buf,
                "truncated central directory extra field",
            )?;
        }
        let (compressed, uncompressed, local_offset, start_disk) = parse_central_zip64_fields(
            &extra_buf,
            compressed_32,
            uncompressed_32,
            local_offset_32,
            start_disk_16,
        )?;
        if start_disk != 0 {
            return Err(archive_metadata_error(
                "multi-disk OPC package entry is unsupported",
            ));
        }
        validate_local_file_header(
            source,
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
                resource_limit(
                    "package uncompressed size",
                    limits.max_total_uncompressed_bytes,
                )
            })?;
        if total_uncompressed > limits.max_total_uncompressed_bytes {
            return Err(resource_limit(
                "package uncompressed size",
                limits.max_total_uncompressed_bytes,
            ));
        }
        cursor = entry_end;
    }
    if cursor != central_end {
        return Err(archive_metadata_error(
            "central directory entry count does not match its declared range",
        ));
    }
    Ok(())
}

fn resolve_central_directory(
    source: &dyn ByteSource,
    end_record: u64,
    max_entries: usize,
) -> Result<(u64, u64, u64), DocsightError> {
    let mut eocd = [0_u8; END_OF_CENTRAL_DIRECTORY_BYTES];
    read_exact_src(
        source,
        end_record,
        &mut eocd,
        "truncated end of central directory record",
    )?;
    let disk = read_u16(&eocd, 4)?;
    let central_disk = read_u16(&eocd, 6)?;
    let disk_entries = read_u16(&eocd, 8)?;
    let total_entries = read_u16(&eocd, 10)?;
    let central_size_32 = read_u32(&eocd, 12)?;
    let central_offset_32 = read_u32(&eocd, 16)?;

    let mut locator = [0_u8; ZIP64_EOCD_LOCATOR_BYTES];
    let has_locator =
        if let Some(locator_offset) = end_record.checked_sub(ZIP64_EOCD_LOCATOR_BYTES as u64) {
            read_exact_src(
                source,
                locator_offset,
                &mut locator,
                "truncated ZIP64 locator",
            )?;
            &locator[..4] == ZIP64_EOCD_LOCATOR_SIGNATURE
        } else {
            false
        };
    let has_sentinel = disk == u16::MAX
        || central_disk == u16::MAX
        || disk_entries == u16::MAX
        || total_entries == u16::MAX
        || central_size_32 == u32::MAX
        || central_offset_32 == u32::MAX;
    if has_sentinel && !has_locator {
        return Err(archive_metadata_error(
            "ZIP64 end of central directory locator is missing",
        ));
    }
    if !has_locator {
        if disk != 0 || central_disk != 0 || disk_entries != total_entries {
            return Err(archive_metadata_error(
                "multi-disk OPC packages are unsupported",
            ));
        }
        if usize::from(total_entries) > max_entries {
            return Err(resource_limit("package entry count", max_entries as u64));
        }
        let central_size = u64::from(central_size_32);
        let central_offset = u64::from(central_offset_32);
        let central_end = central_offset
            .checked_add(central_size)
            .ok_or_else(|| archive_metadata_error("central directory range overflow"))?;
        if central_end != end_record {
            return Err(archive_metadata_error(
                "central directory range does not end at its terminal record",
            ));
        }
        return Ok((central_offset, central_end, u64::from(total_entries)));
    }
    let locator_offset = end_record - ZIP64_EOCD_LOCATOR_BYTES as u64;
    let locator_disk = read_u32(&locator, 4)?;
    let eocd64_offset = read_u64(&locator, 8)?;
    let total_disks = read_u32(&locator, 16)?;
    if locator_disk != 0 || total_disks != 1 {
        return Err(archive_metadata_error(
            "multi-disk ZIP64 OPC packages are unsupported",
        ));
    }
    let eocd64_fixed_end = eocd64_offset
        .checked_add(ZIP64_EOCD_FIXED_BYTES as u64)
        .ok_or_else(|| archive_metadata_error("ZIP64 EOCD range overflow"))?;
    if eocd64_fixed_end > locator_offset {
        return Err(archive_metadata_error("truncated ZIP64 EOCD record"));
    }
    let mut eocd64 = [0_u8; ZIP64_EOCD_FIXED_BYTES];
    read_exact_src(
        source,
        eocd64_offset,
        &mut eocd64,
        "truncated ZIP64 EOCD record",
    )?;
    if &eocd64[..4] != ZIP64_EOCD_SIGNATURE {
        return Err(archive_metadata_error("invalid ZIP64 EOCD signature"));
    }
    let remaining_size = read_u64(&eocd64, 4)?;
    if remaining_size < 44 {
        return Err(archive_metadata_error(
            "ZIP64 EOCD record size is too small",
        ));
    }
    let eocd64_end = eocd64_offset
        .checked_add(12)
        .and_then(|value| value.checked_add(remaining_size))
        .ok_or_else(|| archive_metadata_error("ZIP64 EOCD record end overflow"))?;
    if eocd64_end != locator_offset {
        return Err(archive_metadata_error(
            "ZIP64 EOCD record does not end at its locator",
        ));
    }
    let disk_64 = read_u32(&eocd64, 16)?;
    let central_disk_64 = read_u32(&eocd64, 20)?;
    let disk_entries_64 = read_u64(&eocd64, 24)?;
    let total_entries_64 = read_u64(&eocd64, 32)?;
    let central_size_64 = read_u64(&eocd64, 40)?;
    let central_offset_64 = read_u64(&eocd64, 48)?;
    if disk_64 != 0 || central_disk_64 != 0 || disk_entries_64 != total_entries_64 {
        return Err(archive_metadata_error(
            "multi-disk ZIP64 OPC packages are unsupported",
        ));
    }
    if (disk != u16::MAX && u32::from(disk) != disk_64)
        || (central_disk != u16::MAX && u32::from(central_disk) != central_disk_64)
        || (disk_entries != u16::MAX && u64::from(disk_entries) != disk_entries_64)
        || (total_entries != u16::MAX && u64::from(total_entries) != total_entries_64)
        || (central_size_32 != u32::MAX && u64::from(central_size_32) != central_size_64)
        || (central_offset_32 != u32::MAX && u64::from(central_offset_32) != central_offset_64)
    {
        return Err(archive_metadata_error(
            "ZIP64 EOCD disagrees with standard EOCD fields",
        ));
    }
    if total_entries_64 > max_entries as u64 {
        return Err(resource_limit("package entry count", max_entries as u64));
    }
    let central_end = central_offset_64
        .checked_add(central_size_64)
        .ok_or_else(|| archive_metadata_error("ZIP64 central directory range overflow"))?;
    if central_end != eocd64_offset {
        return Err(archive_metadata_error(
            "ZIP64 central directory range does not end at its EOCD64 record",
        ));
    }
    Ok((central_offset_64, central_end, total_entries_64))
}

fn find_zip64_extra_field(extra: &[u8]) -> Result<Option<&[u8]>, DocsightError> {
    let mut cursor = 0_usize;
    let mut found = None;
    while cursor < extra.len() {
        let header_end = cursor
            .checked_add(4)
            .ok_or_else(|| archive_metadata_error("ZIP extra field offset overflow"))?;
        let header = extra
            .get(cursor..header_end)
            .ok_or_else(|| archive_metadata_error("truncated ZIP extra field header"))?;
        let id = u16::from_le_bytes([header[0], header[1]]);
        let size = usize::from(u16::from_le_bytes([header[2], header[3]]));
        let payload_end = header_end
            .checked_add(size)
            .ok_or_else(|| archive_metadata_error("ZIP extra field size overflow"))?;
        let payload = extra
            .get(header_end..payload_end)
            .ok_or_else(|| archive_metadata_error("truncated ZIP extra field payload"))?;
        if id == ZIP64_EXTRA_FIELD_ID {
            if found.is_some() {
                return Err(archive_metadata_error("duplicate ZIP64 extra field"));
            }
            found = Some(payload);
        }
        cursor = payload_end;
    }
    Ok(found)
}

fn parse_central_zip64_fields(
    extra: &[u8],
    compressed_32: u32,
    uncompressed_32: u32,
    local_offset_32: u32,
    start_disk_16: u16,
) -> Result<(u64, u64, u64, u32), DocsightError> {
    let need_uncompressed = uncompressed_32 == u32::MAX;
    let need_compressed = compressed_32 == u32::MAX;
    let need_offset = local_offset_32 == u32::MAX;
    let need_disk = start_disk_16 == u16::MAX;
    let expected_len = usize::from(need_uncompressed) * 8
        + usize::from(need_compressed) * 8
        + usize::from(need_offset) * 8
        + usize::from(need_disk) * 4;
    let zip64 = find_zip64_extra_field(extra)?;
    if expected_len == 0 {
        if let Some(payload) = zip64
            && !payload.is_empty()
        {
            return Err(archive_metadata_error(
                "unexpected central directory ZIP64 extra field without sentinels",
            ));
        }
        return Ok((
            u64::from(compressed_32),
            u64::from(uncompressed_32),
            u64::from(local_offset_32),
            u32::from(start_disk_16),
        ));
    }
    let payload = zip64
        .ok_or_else(|| archive_metadata_error("missing ZIP64 extra field in central directory"))?;
    if payload.len() != expected_len {
        return Err(archive_metadata_error(
            "invalid central directory ZIP64 extra field length",
        ));
    }
    let mut cursor = 0_usize;
    let uncompressed = if need_uncompressed {
        let value = read_u64(payload, cursor)?;
        cursor += 8;
        value
    } else {
        u64::from(uncompressed_32)
    };
    let compressed = if need_compressed {
        let value = read_u64(payload, cursor)?;
        cursor += 8;
        value
    } else {
        u64::from(compressed_32)
    };
    let local_offset = if need_offset {
        let value = read_u64(payload, cursor)?;
        cursor += 8;
        value
    } else {
        u64::from(local_offset_32)
    };
    let start_disk = if need_disk {
        read_u32(payload, cursor)?
    } else {
        u32::from(start_disk_16)
    };
    Ok((compressed, uncompressed, local_offset, start_disk))
}

fn parse_local_zip64_sizes(
    extra: &[u8],
    compressed_32: u32,
    uncompressed_32: u32,
) -> Result<(u64, u64), DocsightError> {
    let needs_zip64 = compressed_32 == u32::MAX || uncompressed_32 == u32::MAX;
    let zip64 = find_zip64_extra_field(extra)?;
    let Some(payload) = zip64 else {
        if needs_zip64 {
            return Err(archive_metadata_error(
                "missing ZIP64 extra field in local file header",
            ));
        }
        return Ok((u64::from(compressed_32), u64::from(uncompressed_32)));
    };
    if payload.len() != 16 {
        return Err(archive_metadata_error(
            "invalid local file header ZIP64 extra field length",
        ));
    }
    let uncompressed = read_u64(payload, 0)?;
    let compressed = read_u64(payload, 8)?;
    if (uncompressed_32 != u32::MAX && u64::from(uncompressed_32) != uncompressed)
        || (compressed_32 != u32::MAX && u64::from(compressed_32) != compressed)
    {
        return Err(archive_metadata_error(
            "local file header ZIP64 extra field disagrees with fixed header",
        ));
    }
    Ok((compressed, uncompressed))
}

fn find_end_of_central_directory(source: &dyn ByteSource) -> Result<u64, DocsightError> {
    let total_len = source.len();
    if total_len < END_OF_CENTRAL_DIRECTORY_BYTES as u64 {
        return Err(archive_metadata_error(
            "end of central directory record is missing",
        ));
    }
    let max_window = (END_OF_CENTRAL_DIRECTORY_BYTES + usize::from(u16::MAX)) as u64;
    let window_len = usize::try_from(total_len.min(max_window))
        .map_err(|_| archive_metadata_error("EOCD search window overflow"))?;
    let window_start = total_len - window_len as u64;
    let mut tail = vec![0_u8; window_len];
    read_exact_src(
        source,
        window_start,
        &mut tail,
        "end of central directory record is truncated",
    )?;
    let last_start = tail.len() - END_OF_CENTRAL_DIRECTORY_BYTES;
    for offset in (0..=last_start).rev() {
        if tail.get(offset..offset + 4) != Some(b"PK\x05\x06") {
            continue;
        }
        let comment_length = usize::from(read_u16(&tail, offset + 20)?);
        let record_end = offset
            .checked_add(END_OF_CENTRAL_DIRECTORY_BYTES)
            .and_then(|value| value.checked_add(comment_length))
            .ok_or_else(|| archive_metadata_error("end record range overflow"))?;
        if record_end == tail.len() {
            return window_start
                .checked_add(offset as u64)
                .ok_or_else(|| archive_metadata_error("end record offset overflow"));
        }
    }
    Err(archive_metadata_error(
        "valid end of central directory record is missing",
    ))
}

fn read_exact_src(
    source: &dyn ByteSource,
    offset: u64,
    buf: &mut [u8],
    message: &str,
) -> Result<(), DocsightError> {
    source
        .read_exact_at(offset, buf)
        .map_err(|_| archive_metadata_error(message))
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

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, DocsightError> {
    let end = offset
        .checked_add(8)
        .ok_or_else(|| archive_metadata_error("ZIP metadata offset overflow"))?;
    let value = bytes
        .get(offset..end)
        .ok_or_else(|| archive_metadata_error("truncated ZIP metadata"))?;
    Ok(u64::from_le_bytes([
        value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
    ]))
}

fn archive_metadata_error(message: &str) -> DocsightError {
    DocsightError::MalformedDocument {
        message: format!("invalid OPC package: {message}"),
    }
}

fn validate_local_file_header(
    source: &dyn ByteSource,
    central_offset: u64,
    local_offset: u64,
    central_flags: u16,
    central_compressed: u64,
    central_uncompressed: u64,
) -> Result<(), DocsightError> {
    let fixed_end = local_offset
        .checked_add(LOCAL_FILE_HEADER_BYTES as u64)
        .ok_or_else(|| archive_metadata_error("local file header range overflow"))?;
    if fixed_end > central_offset {
        return Err(archive_metadata_error(
            "local file header exceeds central directory offset",
        ));
    }
    let mut header = [0_u8; LOCAL_FILE_HEADER_BYTES];
    read_exact_src(
        source,
        local_offset,
        &mut header,
        "truncated local file header",
    )?;
    if &header[..4] != b"PK\x03\x04" {
        return Err(archive_metadata_error(
            "invalid local file header signature",
        ));
    }
    let local_flags = read_u16(&header, 6)?;
    let local_compressed_32 = read_u32(&header, 18)?;
    let local_uncompressed_32 = read_u32(&header, 22)?;
    let name_length = u64::from(read_u16(&header, 26)?);
    let extra_length = usize::from(read_u16(&header, 28)?);
    let extra_start = fixed_end
        .checked_add(name_length)
        .ok_or_else(|| archive_metadata_error("local file header range overflow"))?;
    let data_start = extra_start
        .checked_add(extra_length as u64)
        .ok_or_else(|| archive_metadata_error("local file header range overflow"))?;
    let data_end = data_start
        .checked_add(central_compressed)
        .ok_or_else(|| archive_metadata_error("local entry range overflow"))?;
    if data_end > central_offset {
        return Err(archive_metadata_error(
            "compressed entry data exceeds central directory offset",
        ));
    }
    let mut extra = vec![0_u8; extra_length];
    if extra_length > 0 {
        read_exact_src(
            source,
            extra_start,
            &mut extra,
            "truncated local file header extra field",
        )?;
    }
    let (local_compressed, local_uncompressed) =
        parse_local_zip64_sizes(&extra, local_compressed_32, local_uncompressed_32)?;
    if (central_flags & DATA_DESCRIPTOR_FLAG) != (local_flags & DATA_DESCRIPTOR_FLAG) {
        return Err(archive_metadata_error(
            "local and central directory data descriptor flags disagree",
        ));
    }
    if (central_flags & DATA_DESCRIPTOR_FLAG) == 0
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

fn stream_validate_and_hash_xml(
    archive: &mut ZipArchive<BufWindowReader>,
    name: &str,
    limits: ArchiveLimits,
    remaining_archive: &mut u64,
) -> Result<Option<String>, DocsightError> {
    let file = match archive.by_name(name) {
        Ok(file) => file,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(error) => return Err(zip_error(error)),
    };
    let declared_size = file.size();
    let compressed_size = file.compressed_size();
    if declared_size > limits.max_xml_part_bytes {
        return Err(resource_limit("XML part size", limits.max_xml_part_bytes));
    }
    if declared_size > *remaining_archive {
        return Err(resource_limit(
            "package uncompressed size",
            limits.max_total_uncompressed_bytes,
        ));
    }
    let ratio = RatioCheckedReader::new(
        file,
        compressed_size,
        "XML part size",
        limits.max_xml_part_bytes,
        *remaining_archive,
        limits.max_total_uncompressed_bytes,
    )?;
    let hashing = HashingReader::new(ratio);
    let buf_reader = BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, hashing);
    let mut xml = XmlReader::new(buf_reader);
    let valid_res = xml.finish_validating();
    let (mut ratio, sha256) = xml.into_inner().into_inner().finish();
    if let Some(limit_error) = ratio.take_limit_error() {
        return Err(limit_error);
    }
    valid_res?;
    if ratio.inflated_bytes != declared_size {
        return Err(archive_metadata_error(
            "entry uncompressed size does not match central directory",
        ));
    }
    *remaining_archive = remaining_archive
        .checked_sub(ratio.inflated_bytes)
        .ok_or_else(|| {
            resource_limit(
                "package uncompressed size",
                limits.max_total_uncompressed_bytes,
            )
        })?;
    Ok(Some(sha256))
}

fn hash_binary_part(
    archive: &mut ZipArchive<BufWindowReader>,
    name: &str,
    limits: ArchiveLimits,
    remaining_archive: &mut u64,
) -> Result<(String, String), DocsightError> {
    let streamed = stream_hash_part(
        archive,
        name,
        "binary OOXML part size",
        limits.max_binary_part_bytes,
        limits.max_total_uncompressed_bytes,
        remaining_archive,
        true,
    )?;
    Ok((streamed.sha256, streamed.image_format.to_owned()))
}

fn stream_hash_part(
    archive: &mut ZipArchive<BufWindowReader>,
    name: &str,
    part_resource: &'static str,
    part_limit: u64,
    archive_limit: u64,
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
        return Err(resource_limit("package uncompressed size", archive_limit));
    }
    let mut reader = RatioCheckedReader::new(
        file,
        compressed_size,
        part_resource,
        part_limit,
        *remaining_archive,
        archive_limit,
    )?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; DEFAULT_IO_WINDOW_BYTES];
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
        .ok_or_else(|| resource_limit("package uncompressed size", archive_limit))?;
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

fn validate_archive(
    archive: &mut ZipArchive<BufWindowReader>,
    limits: ArchiveLimits,
) -> Result<(), DocsightError> {
    if archive.len() > limits.max_package_entries {
        return Err(resource_limit(
            "package entry count",
            limits.max_package_entries as u64,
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
            resource_limit(
                "package uncompressed size",
                limits.max_total_uncompressed_bytes,
            )
        })?;
        if total > limits.max_total_uncompressed_bytes {
            return Err(resource_limit(
                "package uncompressed size",
                limits.max_total_uncompressed_bytes,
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

struct ContentTypes {
    defaults: BTreeMap<String, String>,
    overrides: BTreeMap<String, String>,
}

impl ContentTypes {
    fn content_type_for(&self, part_name: &str) -> Option<&str> {
        let normalized = part_name.trim_start_matches('/');
        if let Some(ct) = self.overrides.get(normalized) {
            return Some(ct.as_str());
        }
        let ext = normalized.rsplit_once('.')?.1.to_ascii_lowercase();
        self.defaults.get(&ext).map(String::as_str)
    }

    fn overrides_with_type(&self, content_type: &str) -> Vec<String> {
        self.overrides
            .iter()
            .filter(|(_, ct)| ct.as_str() == content_type)
            .map(|(part, _)| part.clone())
            .collect()
    }
}

fn parse_content_types<R: BufRead>(
    reader: &mut XmlReader<R>,
) -> Result<ContentTypes, DocsightError> {
    let mut defaults = BTreeMap::new();
    let mut overrides = BTreeMap::new();
    loop {
        let el = match reader.next_event()? {
            XmlEvent::Start(el) | XmlEvent::Empty(el) => el,
            XmlEvent::End { .. } | XmlEvent::Text(_) => continue,
            XmlEvent::Eof => {
                return Ok(ContentTypes {
                    defaults,
                    overrides,
                });
            }
        };
        match el.name.local.as_str() {
            "Default" => {
                if let (Some(ext), Some(ct)) =
                    (el.attr_local("Extension"), el.attr_local("ContentType"))
                {
                    defaults.insert(ext.to_ascii_lowercase(), ct.to_owned());
                }
            }
            "Override" => {
                if let (Some(part), Some(ct)) =
                    (el.attr_local("PartName"), el.attr_local("ContentType"))
                {
                    let Some(normalized) = crate::parser::normalize_internal_target("", part)
                    else {
                        return Err(DocsightError::MalformedDocument {
                            message: format!(
                                "invalid [Content_Types].xml Override PartName: {part}"
                            ),
                        });
                    };
                    overrides.insert(normalized, ct.to_owned());
                }
            }
            _ => {}
        }
    }
}

fn parse_rel_targets<R: BufRead>(
    reader: &mut XmlReader<R>,
    source_dir: &str,
) -> Result<Vec<(String, String)>, DocsightError> {
    let mut targets = Vec::new();
    loop {
        let el = match reader.next_event()? {
            XmlEvent::Start(el) | XmlEvent::Empty(el) => el,
            XmlEvent::End { .. } | XmlEvent::Text(_) => continue,
            XmlEvent::Eof => return Ok(targets),
        };
        if el.name.local != "Relationship" {
            continue;
        }
        if el.attr_local("TargetMode") == Some("External") {
            continue;
        }
        if let (Some(rel_type), Some(target)) = (el.attr_local("Type"), el.attr_local("Target")) {
            let Some(normalized) = crate::parser::normalize_internal_target(source_dir, target)
            else {
                return Err(DocsightError::MalformedDocument {
                    message: format!("invalid internal relationship target: {target}"),
                });
            };
            targets.push((rel_type.to_owned(), normalized));
        }
    }
}

fn select_single_part(
    rels: &[(String, String)],
    content_types: &ContentTypes,
    rel_suffixes: &[&str],
    mime_types: &[&str],
) -> Option<String> {
    for suffix in rel_suffixes {
        if let Some((_, target)) = rels.iter().find(|(rel_type, _)| rel_type.ends_with(suffix)) {
            return Some(target.clone());
        }
    }
    for mime in mime_types {
        if let Some(part) = content_types.overrides_with_type(mime).into_iter().next() {
            return Some(part);
        }
    }
    None
}

fn collect_parts(
    rels: &[(String, String)],
    content_types: &ContentTypes,
    rel_suffix: &str,
    mime_type: &str,
) -> Vec<String> {
    let mut parts = BTreeSet::new();
    for (rel_type, target) in rels {
        if rel_type.ends_with(rel_suffix) {
            parts.insert(target.clone());
        }
    }
    for part in content_types.overrides_with_type(mime_type) {
        parts.insert(part);
    }
    parts.into_iter().collect()
}

pub(crate) fn part_dir(part_path: &str) -> &str {
    match part_path.rsplit_once('/') {
        Some((dir, _)) => dir,
        None => "",
    }
}

fn part_rels_path(part_path: &str) -> String {
    match part_path.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{part_path}.rels"),
    }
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

    #[test]
    fn open_media_part_enforces_cumulative_package_uncompressed_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::DocxArchive;
        use docsight_core::ResourceBudget;
        use std::io::Write;
        use zip::write::SimpleFileOptions;
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            let options =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            writer.start_file("word/media/one.bin", options)?;
            writer.write_all(&vec![b'a'; 600])?;
            writer.start_file("word/media/two.bin", options)?;
            writer.write_all(&vec![b'b'; 600])?;
            writer.finish()?;
        }
        let budget = ResourceBudget {
            max_package_uncompressed_bytes: Some(1_200),
            ..ResourceBudget::default()
        };
        let mut archive = DocxArchive::open_with_budget(cursor.get_ref(), &budget)?;
        let mut first = archive
            .open_media_part("word/media/one.bin")?
            .ok_or("missing first media part")?;
        let mut buf = Vec::new();
        first.read_to_end(&mut buf)?;
        assert_eq!(first.finish()?, 600);
        assert_eq!(buf.len(), 600);
        assert_eq!(archive.remaining_archive, 600);

        let mut second = archive
            .open_media_part("word/media/two.bin")?
            .ok_or("missing second media part")?;
        buf.clear();
        second.read_to_end(&mut buf)?;
        assert_eq!(second.finish()?, 600);
        assert_eq!(archive.remaining_archive, 0);

        let third = archive.open_media_part("word/media/one.bin");
        assert!(matches!(
            third,
            Err(DocsightError::ResourceLimit { resource, limit: 1_200 })
                if resource == "package uncompressed size"
        ));
        Ok(())
    }
}
