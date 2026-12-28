use crate::artifact::{
    ARTIFACT_EXTENSION, ArtifactBucket, ArtifactCacheKey, ArtifactHit,
    ENCRYPTED_ARTIFACT_EXTENSION, encode_artifact_to_writer, extract_artifact_stream,
    probe_artifact_header, verify_artifact_stream,
};
use crate::crypto::{
    DEFAULT_PBKDF2_ITERATIONS, EncryptionMeta, EnvelopePurpose, SecretBytes, SecretKey,
    open_envelope_stream_to_tempfile, seal_envelope_stream,
};
use crate::entry::{
    EntryProducer, EntryRejection, decode_entry_from_reader, decode_untrusted_entry_from_reader,
    encode_entry_to_anonymous_file, encode_entry_to_file, inspect_untrusted_entry_from_reader,
    probe_header_from_reader, stream_file_sha256, verify_and_decode_untrusted_entry,
    verify_entry_from_reader,
};
use crate::key::{CacheKey, EngineIdentity, decode_sha256, hex, is_sha256};
use crate::manifest::CacheManifest;
use docsight_core::{
    DEFAULT_IO_WINDOW_BYTES, DocsightError, Document, DocumentFormat, DocumentSource,
    FileByteSource, MemByteSource, PressureProbe, SearchSidecarIndex, SearchSidecarReader,
    SpatialSidecarIndex, SpatialSidecarReader,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

pub const DEFAULT_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const DEFAULT_CACHE_MAX_ENTRIES: u64 = 4_096;
pub const ENTRY_EXTENSION: &str = "dscz";
pub const ENCRYPTED_ENTRY_EXTENSION: &str = "dscze";
pub const LEGACY_ENTRY_EXTENSION: &str = "dsc";
pub const SEARCH_SIDECAR_EXTENSION: &str = "search.bin";
pub const SPATIAL_SIDECAR_EXTENSION: &str = "spatial.bin";
pub const ENCRYPTED_SEARCH_SIDECAR_EXTENSION: &str = "search.bine";
pub const ENCRYPTED_SPATIAL_SIDECAR_EXTENSION: &str = "spatial.bine";
pub const ENCRYPTION_META_FILE: &str = "encryption.meta";

const LAYOUT_DIRECTORY: &str = "v1";
const ENTRIES_DIRECTORY: &str = "entries";
const INDEXES_DIRECTORY: &str = "indexes";
const ARTIFACTS_DIRECTORY: &str = "artifacts";
const QUARANTINE_DIRECTORY: &str = "quarantine";
const TEMPORARY_DIRECTORY: &str = "tmp";
const MANIFEST_FILE: &str = "index.bin";
const MANIFEST_STAGING_FILE: &str = "index.bin.tmp";
const MANIFEST_LOCK_FILE: &str = "index.lock";
const ENCRYPTION_META_STAGING_FILE: &str = "encryption.meta.tmp";
const STAGING_SEARCH_FILE: &str = ".staging-search";
const STAGING_SPATIAL_FILE: &str = ".staging-spatial";
const STAGING_ENTRY_FILE: &str = ".staging-entry";
const STAGING_ARTIFACT_FILE: &str = ".staging-artifact";
const CACHEDIR_TAG_NAME: &str = "CACHEDIR.TAG";
const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This directory holds DocSight document IR cache entries.\n";
const MAX_QUARANTINE_FILES: usize = 64;
const MAX_ENCRYPTION_META_BYTES: u64 = 4096;
const STALE_TEMPORARY_AGE: Duration = Duration::from_secs(600);
const MAX_LOOKUP_ATTEMPTS: usize = 3;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheConfig {
    pub directory: PathBuf,
    pub max_bytes: Option<u64>,
    pub max_entries: Option<u64>,
    pub encryption_key: Option<SecretBytes>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Lookup {
    Hit(Box<Document>),
    Miss,
    Quarantined(QuarantineRecord),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EntryLookup {
    Hit(Vec<u8>),
    Miss,
    Quarantined(QuarantineRecord),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SidecarLookup<T> {
    Hit(T),
    Miss,
    Quarantined(QuarantineRecord),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ArtifactLookup {
    Hit(ArtifactHit),
    Miss,
    Quarantined(QuarantineRecord),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreOutcome {
    Stored,
    AlreadyPresent,
    ExceedsLimit,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct QuarantineRecord {
    pub key_sha256: String,
    pub reason: QuarantineReason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuarantineReason {
    NotRegularFile,
    Oversized,
    FileNameMismatch,
    Entry(EntryRejection),
}

impl Serialize for QuarantineReason {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.code())
    }
}

impl QuarantineReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::NotRegularFile => "not_regular_file",
            Self::Oversized => "oversized",
            Self::FileNameMismatch => "file_name_mismatch",
            Self::Entry(rejection) => rejection.code(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CacheStats {
    pub encrypted: bool,
    pub entries: u64,
    pub entry_bytes: u64,
    pub artifact_entries: u64,
    pub artifact_bytes: u64,
    pub current_engine_entries: u64,
    pub other_engine_entries: u64,
    pub unreadable_entries: u64,
    pub in_process_entries: u64,
    pub sandbox_worker_entries: u64,
    pub quarantined_files: u64,
    pub quarantined_bytes: u64,
    pub temporary_files: u64,
    pub max_bytes: Option<u64>,
    pub max_entries: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CacheVerifyReport {
    pub checked: u64,
    pub valid: u64,
    pub other_engine: u64,
    pub quarantined: Vec<QuarantineRecord>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CachePruneReport {
    pub removed_quarantined_files: u64,
    pub removed_temporary_files: u64,
    pub removed_other_engine_entries: u64,
    pub quarantined: Vec<QuarantineRecord>,
    pub evicted_entries: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CacheClearReport {
    pub removed_entries: u64,
    pub removed_quarantined_files: u64,
    pub removed_temporary_files: u64,
}

pub struct DocumentCache {
    root: PathBuf,
    entries: PathBuf,
    indexes: PathBuf,
    artifacts: PathBuf,
    quarantine: PathBuf,
    temporary: PathBuf,
    manifest_path: PathBuf,
    manifest_lock_path: PathBuf,
    max_bytes: Option<u64>,
    max_entries: Option<u64>,
    engine: EngineIdentity,
    master_key: Option<SecretKey>,
    pressure_probe: Option<Arc<dyn PressureProbe>>,
}

impl std::fmt::Debug for DocumentCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DocumentCache")
            .field("entries", &self.entries)
            .field("artifacts", &self.artifacts)
            .field("encrypted", &self.master_key.is_some())
            .field("max_bytes", &self.max_bytes)
            .field("max_entries", &self.max_entries)
            .field("engine", &self.engine)
            .field("has_pressure_probe", &self.pressure_probe.is_some())
            .finish()
    }
}

enum Found<T> {
    Hit(T),
    Miss,
    Quarantined(QuarantineRecord),
}

enum Evidence {
    NotRegularFile,
    Oversized,
    Mismatched(u64, [u8; 32]),
    Digest(u64, [u8; 32], EntryRejection),
}

enum Quarantine {
    Moved(QuarantineRecord),
    Changed,
}

enum Inspection {
    Current(String),
    OtherEngine(String),
    Quarantined(QuarantineRecord),
    Skipped,
}

struct DirEntryInfo {
    path: PathBuf,
    name: String,
    bytes: u64,
    modified: SystemTime,
    regular: bool,
}

struct TeeCopyReader<R, W> {
    reader: R,
    writer: W,
    bytes_copied: u64,
    max_bytes: Option<u64>,
    exceeded_limit: bool,
    write_error: Option<io::Error>,
}

impl<R: Read, W: Write> TeeCopyReader<R, W> {
    fn new(reader: R, writer: W, max_bytes: Option<u64>) -> Self {
        Self {
            reader,
            writer,
            bytes_copied: 0,
            max_bytes,
            exceeded_limit: false,
            write_error: None,
        }
    }
}

impl<R: Read, W: Write> Read for TeeCopyReader<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.reader.read(buf)?;
        if read > 0 {
            let next = self.bytes_copied.saturating_add(read as u64);
            if self.max_bytes.is_some_and(|cap| next > cap) {
                self.exceeded_limit = true;
                return Err(io::Error::other("cache handoff copy exceeded byte limit"));
            }
            if let Err(error) = self.writer.write_all(&buf[..read]) {
                self.write_error = Some(error);
                return Err(io::Error::other("cache handoff copy write failed"));
            }
            self.bytes_copied = next;
        }
        Ok(read)
    }
}

impl DocumentCache {
    pub fn open(config: &CacheConfig, engine: EngineIdentity) -> Result<Self, DocsightError> {
        Self::open_with_kdf_iterations(config, engine, DEFAULT_PBKDF2_ITERATIONS)
    }

    fn open_with_kdf_iterations(
        config: &CacheConfig,
        engine: EngineIdentity,
        kdf_iterations: u32,
    ) -> Result<Self, DocsightError> {
        if config.max_bytes == Some(0) || config.max_entries == Some(0) {
            return Err(DocsightError::InvalidArgument {
                message: "cache limits must be greater than zero".to_owned(),
            });
        }
        if let Some(key) = &config.encryption_key
            && key.is_empty()
        {
            return Err(DocsightError::InvalidArgument {
                message: "cache encryption key must not be empty".to_owned(),
            });
        }
        ensure_directory(&config.directory)?;
        let root = config.directory.join(LAYOUT_DIRECTORY);
        ensure_directory(&root)?;
        let entries = root.join(ENTRIES_DIRECTORY);
        let indexes = root.join(INDEXES_DIRECTORY);
        let artifacts = root.join(ARTIFACTS_DIRECTORY);
        let quarantine = root.join(QUARANTINE_DIRECTORY);
        let temporary = root.join(TEMPORARY_DIRECTORY);
        for directory in [&entries, &indexes, &artifacts, &quarantine, &temporary] {
            ensure_directory(directory)?;
        }
        for bucket in ArtifactBucket::ALL {
            ensure_directory(&artifacts.join(bucket.dir_name()))?;
        }
        write_tag(&root, &temporary)?;
        let manifest_lock_path = root.join(MANIFEST_LOCK_FILE);
        let manifest_path = root.join(MANIFEST_FILE);
        let master_key = resolve_encryption_key(
            CacheLayoutPaths {
                root: &root,
                entries: &entries,
                indexes: &indexes,
                artifacts: &artifacts,
                temporary: &temporary,
                lock_path: &manifest_lock_path,
            },
            config.encryption_key.as_ref(),
            kdf_iterations,
        )?;
        Ok(Self {
            root,
            entries,
            indexes,
            artifacts,
            quarantine,
            temporary,
            manifest_path,
            manifest_lock_path,
            max_bytes: config.max_bytes,
            max_entries: config.max_entries,
            engine,
            master_key,
            pressure_probe: None,
        })
    }

    pub fn open_with_pressure_probe(
        config: &CacheConfig,
        engine: EngineIdentity,
        pressure_probe: Arc<dyn PressureProbe>,
    ) -> Result<Self, DocsightError> {
        Ok(Self::open(config, engine)?.with_pressure_probe(pressure_probe))
    }

    pub fn with_pressure_probe(mut self, pressure_probe: Arc<dyn PressureProbe>) -> Self {
        self.pressure_probe = Some(pressure_probe);
        self
    }

    pub fn is_encrypted(&self) -> bool {
        self.master_key.is_some()
    }

    pub fn root_dir(&self) -> &Path {
        &self.root
    }

    pub fn password_binding(&self, role: &[u8], password: &[u8]) -> Option<String> {
        if password.is_empty() {
            return None;
        }
        self.master_key
            .as_ref()
            .map(|key| hex(&key.password_binding(role, password)))
    }

    pub fn key_for_with_password(&self, source: &DocumentSource, password: &[u8]) -> CacheKey {
        CacheKey::document_ir(source, &self.engine)
            .with_password_binding(self.password_binding(b"pdf", password))
    }

    pub fn artifact_key(
        &self,
        bucket: ArtifactBucket,
        inputs: Vec<(DocumentFormat, String)>,
        options_fingerprint: String,
        passwords: &[(&[u8], &[u8])],
    ) -> ArtifactCacheKey {
        let mut bindings = Vec::new();
        if let Some(master_key) = &self.master_key {
            for (role, password) in passwords {
                if !password.is_empty() {
                    bindings.push(hex(&master_key.password_binding(role, password)));
                }
            }
        }
        ArtifactCacheKey::new(
            bucket,
            self.engine.clone(),
            inputs,
            options_fingerprint,
            bindings,
        )
    }

    pub fn engine(&self) -> &EngineIdentity {
        &self.engine
    }

    pub fn max_bytes(&self) -> Option<u64> {
        self.max_bytes
    }

    pub fn copy_entry_to_file(
        &self,
        key: &CacheKey,
        destination: &Path,
    ) -> Result<EntryLookup, DocsightError> {
        if self.master_key.is_some() {
            return Err(DocsightError::InvalidArgument {
                message: "raw entry file copy is not permitted on an encrypted cache".to_owned(),
            });
        }
        self.require_engine(key)?;
        let digest_bytes = key.digest_bytes();
        let digest = hex(&digest_bytes);
        let path = self.entry_path(&digest);
        for _ in 0..MAX_LOOKUP_ATTEMPTS {
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(match self.check_legacy_entry::<()>(&digest)? {
                        Found::Hit(_) => EntryLookup::Miss,
                        Found::Miss => EntryLookup::Miss,
                        Found::Quarantined(record) => EntryLookup::Quarantined(record),
                    });
                }
                Err(source) => return Err(DocsightError::Io { path, source }),
            };
            let outcome = if !metadata.file_type().is_file() {
                self.quarantine_file(&path, &digest, Evidence::NotRegularFile)?
            } else if self.max_bytes.is_some_and(|cap| metadata.len() > cap) {
                self.quarantine_file(&path, &digest, Evidence::Oversized)?
            } else {
                let mut file = match File::open(&path) {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Ok(EntryLookup::Miss);
                    }
                    Err(source) => return Err(DocsightError::Io { path, source }),
                };
                let dest_dir = destination
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let staged = tempfile::NamedTempFile::new_in(dest_dir).map_err(|source| {
                    DocsightError::Io {
                        path: destination.to_path_buf(),
                        source,
                    }
                })?;
                let writer = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, staged);
                let mut tee = TeeCopyReader::new(&mut file, writer, self.max_bytes);
                let verify_result = {
                    let mut verify_reader =
                        BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, &mut tee);
                    verify_entry_from_reader(&mut verify_reader, key)
                };
                if let Some(source) = tee.write_error.take() {
                    return Err(DocsightError::Io {
                        path: destination.to_path_buf(),
                        source,
                    });
                }
                if tee.exceeded_limit {
                    drop(tee);
                    self.quarantine_file(&path, &digest, Evidence::Oversized)?
                } else {
                    match verify_result {
                        Ok(_) => {
                            let copied = tee.bytes_copied;
                            let mut writer = tee.writer;
                            writer.flush().map_err(|source| DocsightError::Io {
                                path: destination.to_path_buf(),
                                source,
                            })?;
                            let staged =
                                writer.into_inner().map_err(|error| DocsightError::Io {
                                    path: destination.to_path_buf(),
                                    source: error.into_error(),
                                })?;
                            staged.persist_noclobber(destination).map_err(|error| {
                                DocsightError::Io {
                                    path: destination.to_path_buf(),
                                    source: error.error,
                                }
                            })?;
                            self.record_access(digest_bytes, copied)?;
                            return Ok(EntryLookup::Hit(Vec::new()));
                        }
                        Err(rejection) => {
                            drop(tee);
                            let Some((observed_len, observed_sha)) = stream_file_sha256(&path)?
                            else {
                                return Ok(EntryLookup::Miss);
                            };
                            self.quarantine_file(
                                &path,
                                &digest,
                                Evidence::Digest(observed_len, observed_sha, rejection),
                            )?
                        }
                    }
                }
            };
            if let Quarantine::Moved(record) = outcome {
                self.remove_from_manifest(&digest_bytes)?;
                self.remove_sidecars(&digest)?;
                return Ok(EntryLookup::Quarantined(record));
            }
        }
        Err(DocsightError::BackendFailure {
            backend: "docsight-cache".to_owned(),
            message: format!(
                "cache entry {digest} changed {MAX_LOOKUP_ATTEMPTS} times while it was being validated"
            ),
        })
    }

    pub fn accept_entry_file(
        &self,
        key: &CacheKey,
        source_path: &Path,
    ) -> Result<Result<StoreOutcome, QuarantineRecord>, DocsightError> {
        if self.master_key.is_some() {
            return Err(DocsightError::InvalidArgument {
                message: "raw entry file accept is not permitted on an encrypted cache".to_owned(),
            });
        }
        self.require_engine(key)?;
        let metadata = fs::symlink_metadata(source_path).map_err(|source| DocsightError::Io {
            path: source_path.to_path_buf(),
            source,
        })?;
        if !metadata.file_type().is_file() {
            return Err(DocsightError::InvalidArgument {
                message: "cache handoff result must be a regular file".to_owned(),
            });
        }
        let file_len = metadata.len();
        if self.max_bytes.is_some_and(|cap| file_len > cap) {
            return Ok(Ok(StoreOutcome::ExceedsLimit));
        }
        let mut opened = File::open(source_path).map_err(|source| DocsightError::Io {
            path: source_path.to_path_buf(),
            source,
        })?;
        let staged = tempfile::NamedTempFile::new_in(&self.temporary).map_err(|source| {
            DocsightError::Io {
                path: self.temporary.clone(),
                source,
            }
        })?;
        let writer = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, staged);
        let mut tee = TeeCopyReader::new(&mut opened, writer, self.max_bytes);
        let decode_result = {
            let reader = BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, &mut tee);
            decode_untrusted_entry_from_reader(reader, key)
        };
        if let Some(source) = tee.write_error.take() {
            return Err(DocsightError::Io {
                path: self.temporary.clone(),
                source,
            });
        }
        if tee.exceeded_limit {
            return Ok(Ok(StoreOutcome::ExceedsLimit));
        }
        match decode_result {
            Ok(document) => {
                let copied_len = tee.bytes_copied;
                let mut writer = tee.writer;
                writer.flush().map_err(|source| DocsightError::Io {
                    path: self.temporary.clone(),
                    source,
                })?;
                let staged = writer.into_inner().map_err(|error| DocsightError::Io {
                    path: self.temporary.clone(),
                    source: error.into_error(),
                })?;
                staged
                    .as_file()
                    .sync_all()
                    .map_err(|source| DocsightError::Io {
                        path: staged.path().to_path_buf(),
                        source,
                    })?;
                let staged_path = staged.into_temp_path();
                if self.max_bytes.is_some_and(|cap| copied_len > cap) {
                    return Ok(Ok(StoreOutcome::ExceedsLimit));
                }
                let digest_bytes = key.digest_bytes();
                let digest = hex(&digest_bytes);
                let entry_path = self.entry_path(&digest);
                let search_path = self.search_sidecar_path(&digest);
                let spatial_path = self.spatial_sidecar_path(&digest);
                let _lock = self.lock_manifest()?;
                let mut manifest = self.load_manifest_locked()?;
                let mut evicted = 0_u64;
                if let Some(outcome) =
                    self.ensure_disk_space_locked(&mut manifest, copied_len, &mut evicted)?
                {
                    if evicted > 0 {
                        self.save_manifest_locked(&manifest)?;
                    }
                    return Ok(Ok(outcome));
                }
                let search_replace =
                    self.sidecar_needs_rebuild(&search_path, &document.sha256, digest_bytes, true);
                if search_replace.0 {
                    let staging = self.temporary.join(STAGING_SEARCH_FILE);
                    self.write_sidecar_staged_locked(
                        &staging,
                        &search_path,
                        search_replace.1,
                        EnvelopePurpose::SearchSidecar,
                        digest_bytes,
                        |writer| SearchSidecarIndex::build(&document)?.write_to(writer),
                    )?;
                }
                let spatial_replace = self.sidecar_needs_rebuild(
                    &spatial_path,
                    &document.sha256,
                    digest_bytes,
                    false,
                );
                if spatial_replace.0 {
                    let staging = self.temporary.join(STAGING_SPATIAL_FILE);
                    self.write_sidecar_staged_locked(
                        &staging,
                        &spatial_path,
                        spatial_replace.1,
                        EnvelopePurpose::SpatialSidecar,
                        digest_bytes,
                        |writer| SpatialSidecarIndex::build(&document)?.write_to(writer),
                    )?;
                }
                let outcome = self.publish_staged_file_locked(staged_path.as_ref(), &entry_path)?;
                let (existed, changed) = manifest.touch(digest_bytes);
                let mut dirty = changed;
                if !existed {
                    manifest.upsert(digest_bytes, copied_len);
                    dirty = true;
                }
                evicted = evicted.saturating_add(self.apply_evictions(&mut manifest)?);
                if dirty || evicted > 0 {
                    self.save_manifest_locked(&manifest)?;
                }
                drop(_lock);
                self.remove_stale_temporary_files(false)?;
                Ok(Ok(outcome))
            }
            Err(rejection) => {
                drop(tee);
                let digest = key.digest()?;
                let reason = QuarantineReason::Entry(rejection);
                let name = quarantine_name(&digest, reason);
                let target = self.quarantine.join(name);
                let mut src = File::open(source_path).map_err(|source| DocsightError::Io {
                    path: source_path.to_path_buf(),
                    source,
                })?;
                let staging = self.temporary.join(STAGING_ENTRY_FILE);
                remove_if_present(&staging)?;
                let mut dst = File::options()
                    .write(true)
                    .create_new(true)
                    .open(&staging)
                    .map_err(|source| DocsightError::Io {
                        path: staging.clone(),
                        source,
                    })?;
                io::copy(&mut src, &mut dst).map_err(|source| DocsightError::Io {
                    path: staging.clone(),
                    source,
                })?;
                dst.sync_all().map_err(|source| DocsightError::Io {
                    path: staging.clone(),
                    source,
                })?;
                drop(dst);
                fs::rename(&staging, &target).map_err(|source| DocsightError::Io {
                    path: target,
                    source,
                })?;
                self.trim_quarantine()?;
                Ok(Err(QuarantineRecord {
                    key_sha256: digest,
                    reason,
                }))
            }
        }
    }

    pub fn key_for(&self, source: &DocumentSource) -> CacheKey {
        CacheKey::document_ir(source, &self.engine)
    }

    pub fn get(&self, key: &CacheKey) -> Result<Lookup, DocsightError> {
        Ok(
            match self.lookup_stream(key, &|reader| {
                decode_entry_from_reader(reader, key).map(Box::new)
            })? {
                Found::Hit(document) => Lookup::Hit(document),
                Found::Miss => Lookup::Miss,
                Found::Quarantined(record) => Lookup::Quarantined(record),
            },
        )
    }

    pub fn get_entry(&self, key: &CacheKey) -> Result<EntryLookup, DocsightError> {
        if self.master_key.is_some() {
            return Err(DocsightError::InvalidArgument {
                message: "raw entry byte lookup is not permitted on an encrypted cache".to_owned(),
            });
        }
        Ok(match self.lookup_entry(key)? {
            Found::Hit(bytes) => EntryLookup::Hit(bytes),
            Found::Miss => EntryLookup::Miss,
            Found::Quarantined(record) => EntryLookup::Quarantined(record),
        })
    }

    pub fn get_search_reader(
        &self,
        key: &CacheKey,
    ) -> Result<SidecarLookup<SearchSidecarReader>, DocsightError> {
        self.require_engine(key)?;
        let digest = key.digest()?;
        let path = self.search_sidecar_path(&digest);
        self.open_sidecar_reader(
            &path,
            &digest,
            "search",
            EnvelopePurpose::SearchSidecar,
            |source| {
                let reader = SearchSidecarReader::open(source)?;
                reader.verify_document_sha256(&key.document_sha256)?;
                reader.verify_checksum()?;
                Ok(reader)
            },
        )
    }

    pub fn get_spatial_reader(
        &self,
        key: &CacheKey,
    ) -> Result<SidecarLookup<SpatialSidecarReader>, DocsightError> {
        self.require_engine(key)?;
        let digest = key.digest()?;
        let path = self.spatial_sidecar_path(&digest);
        self.open_sidecar_reader(
            &path,
            &digest,
            "spatial",
            EnvelopePurpose::SpatialSidecar,
            |source| {
                let reader = SpatialSidecarReader::open(source)?;
                reader.verify_document_sha256(&key.document_sha256)?;
                reader.verify_checksum()?;
                Ok(reader)
            },
        )
    }

    pub fn get_search_index(
        &self,
        key: &CacheKey,
    ) -> Result<SidecarLookup<SearchSidecarIndex>, DocsightError> {
        self.require_engine(key)?;
        let digest = key.digest()?;
        let path = self.search_sidecar_path(&digest);
        self.open_sidecar_reader(
            &path,
            &digest,
            "search",
            EnvelopePurpose::SearchSidecar,
            |source| {
                let index = SearchSidecarIndex::from_source(source)?;
                index.verify_document_sha256(&key.document_sha256)?;
                Ok(index)
            },
        )
    }

    pub fn get_spatial_index(
        &self,
        key: &CacheKey,
    ) -> Result<SidecarLookup<SpatialSidecarIndex>, DocsightError> {
        self.require_engine(key)?;
        let digest = key.digest()?;
        let path = self.spatial_sidecar_path(&digest);
        self.open_sidecar_reader(
            &path,
            &digest,
            "spatial",
            EnvelopePurpose::SpatialSidecar,
            |source| {
                let index = SpatialSidecarIndex::from_source(source)?;
                index.verify_document_sha256(&key.document_sha256)?;
                Ok(index)
            },
        )
    }

    pub fn revalidate(&self, key: &CacheKey) -> Result<Option<QuarantineRecord>, DocsightError> {
        Ok(
            match self.lookup_stream(key, &|reader| {
                decode_untrusted_entry_from_reader(reader, key).map(|_| ())
            })? {
                Found::Quarantined(record) => Some(record),
                Found::Hit(()) | Found::Miss => None,
            },
        )
    }

    pub fn put(
        &self,
        key: &CacheKey,
        document: &Document,
        producer: EntryProducer,
    ) -> Result<StoreOutcome, DocsightError> {
        self.require_engine(key)?;
        let digest_bytes = key.digest_bytes();
        let digest = hex(&digest_bytes);
        let entry_path = self.entry_path(&digest);
        let search_path = self.search_sidecar_path(&digest);
        let spatial_path = self.spatial_sidecar_path(&digest);

        let _lock = self.lock_manifest()?;
        let entry_staging = self.temporary.join(STAGING_ENTRY_FILE);
        remove_if_present(&entry_staging)?;
        let entry_bytes = if let Some(master_key) = &self.master_key {
            let (mut plain_file, plain_len) =
                encode_entry_to_anonymous_file(key, document, producer, &self.temporary)?;
            seal_file_to_staging(
                master_key,
                EnvelopePurpose::IrEntry,
                digest_bytes,
                &mut plain_file,
                plain_len,
                &entry_staging,
            )?
        } else {
            encode_entry_to_file(key, document, producer, &self.temporary, &entry_staging)?
        };
        if self.max_bytes.is_some_and(|cap| entry_bytes > cap) {
            let _ = remove_if_present(&entry_staging);
            return Ok(StoreOutcome::ExceedsLimit);
        }

        let mut manifest = self.load_manifest_locked()?;
        let mut evicted = 0_u64;
        if let Some(outcome) =
            self.ensure_disk_space_locked(&mut manifest, entry_bytes, &mut evicted)?
        {
            let _ = remove_if_present(&entry_staging);
            if evicted > 0 {
                self.save_manifest_locked(&manifest)?;
            }
            return Ok(outcome);
        }

        let search_replace =
            self.sidecar_needs_rebuild(&search_path, &document.sha256, digest_bytes, true);
        if search_replace.0 {
            let staging = self.temporary.join(STAGING_SEARCH_FILE);
            self.write_sidecar_staged_locked(
                &staging,
                &search_path,
                search_replace.1,
                EnvelopePurpose::SearchSidecar,
                digest_bytes,
                |writer| SearchSidecarIndex::build(document)?.write_to(writer),
            )?;
        }
        let spatial_replace =
            self.sidecar_needs_rebuild(&spatial_path, &document.sha256, digest_bytes, false);
        if spatial_replace.0 {
            let staging = self.temporary.join(STAGING_SPATIAL_FILE);
            self.write_sidecar_staged_locked(
                &staging,
                &spatial_path,
                spatial_replace.1,
                EnvelopePurpose::SpatialSidecar,
                digest_bytes,
                |writer| SpatialSidecarIndex::build(document)?.write_to(writer),
            )?;
        }

        let outcome = self.publish_staged_file_locked(&entry_staging, &entry_path)?;
        let (existed, changed) = manifest.touch(digest_bytes);
        let mut dirty = changed;
        if !existed {
            manifest.upsert(digest_bytes, entry_bytes);
            dirty = true;
        }
        evicted = evicted.saturating_add(self.apply_evictions(&mut manifest)?);
        if dirty || evicted > 0 {
            self.save_manifest_locked(&manifest)?;
        }
        drop(_lock);
        self.remove_stale_temporary_files(false)?;
        Ok(outcome)
    }

    pub fn put_artifact(
        &self,
        key: &ArtifactCacheKey,
        metadata: &[u8],
        files: &[(&str, &Path)],
    ) -> Result<StoreOutcome, DocsightError> {
        self.require_artifact_engine(key)?;
        let digest_bytes = key.digest_bytes();
        let digest = hex(&digest_bytes);
        let target = self.artifact_path(key.bucket, &digest);
        let _lock = self.lock_manifest()?;
        let staging = self.temporary.join(STAGING_ARTIFACT_FILE);
        remove_if_present(&staging)?;
        let artifact_bytes = if let Some(master_key) = &self.master_key {
            let mut plain_file =
                tempfile::tempfile_in(&self.temporary).map_err(|source| DocsightError::Io {
                    path: self.temporary.clone(),
                    source,
                })?;
            let plain_len = {
                let mut writer = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, &mut plain_file);
                let written = encode_artifact_to_writer(key, metadata, files, &mut writer)?;
                writer.flush().map_err(|source| DocsightError::Io {
                    path: self.temporary.clone(),
                    source,
                })?;
                written
            };
            plain_file
                .seek(SeekFrom::Start(0))
                .map_err(|source| DocsightError::Io {
                    path: self.temporary.clone(),
                    source,
                })?;
            seal_file_to_staging(
                master_key,
                EnvelopePurpose::ArtifactEntry,
                digest_bytes,
                &mut plain_file,
                plain_len,
                &staging,
            )?
        } else {
            let mut options = File::options();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let file = options.open(&staging).map_err(|source| DocsightError::Io {
                path: staging.clone(),
                source,
            })?;
            let mut writer = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, file);
            let written = match encode_artifact_to_writer(key, metadata, files, &mut writer) {
                Ok(written) => written,
                Err(error) => {
                    let _ = remove_if_present(&staging);
                    return Err(error);
                }
            };
            let file = writer.into_inner().map_err(|error| DocsightError::Io {
                path: staging.clone(),
                source: error.into_error(),
            })?;
            file.sync_all().map_err(|source| DocsightError::Io {
                path: staging.clone(),
                source,
            })?;
            written
        };
        if self.max_bytes.is_some_and(|cap| artifact_bytes > cap) {
            let _ = remove_if_present(&staging);
            return Ok(StoreOutcome::ExceedsLimit);
        }
        let mut manifest = self.load_manifest_locked()?;
        let mut evicted = 0_u64;
        if let Some(outcome) =
            self.ensure_disk_space_locked(&mut manifest, artifact_bytes, &mut evicted)?
        {
            let _ = remove_if_present(&staging);
            if evicted > 0 {
                self.save_manifest_locked(&manifest)?;
            }
            return Ok(outcome);
        }
        let outcome = self.publish_staged_file_locked(&staging, &target)?;
        let (existed, changed) = manifest.touch(digest_bytes);
        let mut dirty = changed;
        if !existed {
            manifest.upsert(digest_bytes, artifact_bytes);
            dirty = true;
        }
        evicted = evicted.saturating_add(self.apply_evictions(&mut manifest)?);
        if dirty || evicted > 0 {
            self.save_manifest_locked(&manifest)?;
        }
        drop(_lock);
        self.remove_stale_temporary_files(false)?;
        Ok(outcome)
    }

    pub fn get_artifact(
        &self,
        key: &ArtifactCacheKey,
        extract_dir: &Path,
    ) -> Result<ArtifactLookup, DocsightError> {
        self.require_artifact_engine(key)?;
        let digest_bytes = key.digest_bytes();
        let digest = hex(&digest_bytes);
        let path = self.artifact_path(key.bucket, &digest);
        for _ in 0..MAX_LOOKUP_ATTEMPTS {
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(ArtifactLookup::Miss);
                }
                Err(source) => return Err(DocsightError::Io { path, source }),
            };
            let outcome = if !metadata.file_type().is_file() {
                self.quarantine_artifact_file(&path, key.bucket, &digest, Evidence::NotRegularFile)?
            } else if self.max_bytes.is_some_and(|cap| metadata.len() > cap) {
                self.quarantine_artifact_file(&path, key.bucket, &digest, Evidence::Oversized)?
            } else {
                let mut file = match File::open(&path) {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Ok(ArtifactLookup::Miss);
                    }
                    Err(source) => return Err(DocsightError::Io { path, source }),
                };
                let size_bytes = metadata.len();
                let extract_attempt = if let Some(master_key) = &self.master_key {
                    match open_envelope_stream_to_tempfile(
                        master_key,
                        EnvelopePurpose::ArtifactEntry,
                        Some(digest_bytes),
                        &mut file,
                        &self.temporary,
                    ) {
                        Ok((_, plain_file)) => {
                            let mut reader =
                                BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, plain_file);
                            extract_artifact_stream(&mut reader, key, extract_dir)
                        }
                        Err(DocsightError::VerificationFailed { .. }) => {
                            Err(EntryRejection::PayloadDigest)
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    let mut reader = BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, file);
                    extract_artifact_stream(&mut reader, key, extract_dir)
                };
                match extract_attempt {
                    Ok(hit) => {
                        self.record_access(digest_bytes, size_bytes)?;
                        return Ok(ArtifactLookup::Hit(hit));
                    }
                    Err(rejection) => {
                        let _ = clear_extract_dir_best_effort(extract_dir);
                        let Some((observed_len, observed_sha)) = stream_file_sha256(&path)? else {
                            return Ok(ArtifactLookup::Miss);
                        };
                        self.quarantine_artifact_file(
                            &path,
                            key.bucket,
                            &digest,
                            Evidence::Digest(observed_len, observed_sha, rejection),
                        )?
                    }
                }
            };
            if let Quarantine::Moved(record) = outcome {
                self.remove_from_manifest(&digest_bytes)?;
                return Ok(ArtifactLookup::Quarantined(record));
            }
        }
        Err(DocsightError::BackendFailure {
            backend: "docsight-cache".to_owned(),
            message: format!(
                "artifact cache entry {digest} changed {MAX_LOOKUP_ATTEMPTS} times while it was being validated"
            ),
        })
    }

    pub fn accept_entry_bytes(
        &self,
        key: &CacheKey,
        bytes: &[u8],
    ) -> Result<Result<StoreOutcome, QuarantineRecord>, DocsightError> {
        if self.master_key.is_some() {
            return Err(DocsightError::InvalidArgument {
                message: "raw entry byte accept is not permitted on an encrypted cache".to_owned(),
            });
        }
        self.require_engine(key)?;
        if self.max_bytes.is_some_and(|cap| bytes.len() as u64 > cap) {
            return Ok(Ok(StoreOutcome::ExceedsLimit));
        }
        match verify_and_decode_untrusted_entry(bytes, key) {
            Ok(document) => {
                let digest_bytes = key.digest_bytes();
                let digest = hex(&digest_bytes);
                let outcome =
                    self.store_validated_entry(digest_bytes, &digest, &document, bytes)?;
                Ok(Ok(outcome))
            }
            Err(rejection) => {
                let digest = key.digest()?;
                let reason = QuarantineReason::Entry(rejection);
                let name = quarantine_name(&digest, reason);
                self.publish_replacing(&self.quarantine.join(name), bytes)?;
                self.trim_quarantine()?;
                Ok(Err(QuarantineRecord {
                    key_sha256: digest,
                    reason,
                }))
            }
        }
    }

    pub fn stats(&self) -> Result<CacheStats, DocsightError> {
        let mut stats = CacheStats {
            encrypted: self.master_key.is_some(),
            entries: 0,
            entry_bytes: 0,
            artifact_entries: 0,
            artifact_bytes: 0,
            current_engine_entries: 0,
            other_engine_entries: 0,
            unreadable_entries: 0,
            in_process_entries: 0,
            sandbox_worker_entries: 0,
            quarantined_files: 0,
            quarantined_bytes: 0,
            temporary_files: 0,
            max_bytes: self.max_bytes,
            max_entries: self.max_entries,
        };
        let entry_ext = self.active_entry_extension();
        for_each_dir_entry(&self.entries, |file| {
            if entry_digest_for_ext(&file.name, entry_ext).is_none() {
                return Ok(());
            }
            stats.entries += 1;
            stats.entry_bytes += file.bytes;
            let Some((key, producer)) = file
                .regular
                .then(|| self.probe_entry_file(&file.path))
                .flatten()
            else {
                stats.unreadable_entries += 1;
                return Ok(());
            };
            if key.engine == self.engine {
                stats.current_engine_entries += 1;
            } else {
                stats.other_engine_entries += 1;
            }
            match producer {
                EntryProducer::InProcess => stats.in_process_entries += 1,
                EntryProducer::SandboxWorker => stats.sandbox_worker_entries += 1,
            }
            Ok(())
        })?;
        let artifact_ext = self.active_artifact_extension();
        for bucket in ArtifactBucket::ALL {
            for_each_dir_entry(&self.artifact_bucket_dir(bucket), |file| {
                if entry_digest_for_ext(&file.name, artifact_ext).is_none() {
                    return Ok(());
                }
                stats.artifact_entries += 1;
                stats.artifact_bytes += file.bytes;
                let Some(key) = file
                    .regular
                    .then(|| self.probe_artifact_file(&file.path))
                    .flatten()
                else {
                    stats.unreadable_entries += 1;
                    return Ok(());
                };
                if key.engine == self.engine {
                    stats.current_engine_entries += 1;
                } else {
                    stats.other_engine_entries += 1;
                }
                Ok(())
            })?;
        }
        for_each_dir_entry(&self.quarantine, |file| {
            stats.quarantined_files += 1;
            stats.quarantined_bytes += file.bytes;
            Ok(())
        })?;
        for_each_dir_entry(&self.temporary, |_file| {
            stats.temporary_files += 1;
            Ok(())
        })?;
        Ok(stats)
    }

    pub fn verify(&self) -> Result<CacheVerifyReport, DocsightError> {
        let mut report = CacheVerifyReport {
            checked: 0,
            valid: 0,
            other_engine: 0,
            quarantined: Vec::new(),
        };
        let _lock = self.lock_manifest()?;
        let mut manifest = self.load_manifest_locked()?;
        let mut manifest_dirty = false;
        let mut valid_digests = BTreeMap::new();
        let entry_ext = self.active_entry_extension();
        for_each_dir_entry(&self.entries, |file| {
            if is_legacy_entry_name(&file.name) {
                if let Some(record) = self.quarantine_legacy_file(&file)? {
                    report.quarantined.push(record);
                    report.checked += 1;
                }
                return Ok(());
            }
            if entry_digest_for_ext(&file.name, entry_ext).is_none() {
                return Ok(());
            }
            match self.inspect_file(&file)? {
                Inspection::Current(document_sha256) => {
                    report.valid += 1;
                    if let Some(digest) = entry_digest_for_ext(&file.name, entry_ext) {
                        valid_digests.insert(digest, document_sha256);
                    }
                }
                Inspection::OtherEngine(document_sha256) => {
                    report.other_engine += 1;
                    if let Some(digest) = entry_digest_for_ext(&file.name, entry_ext) {
                        valid_digests.insert(digest, document_sha256);
                    }
                }
                Inspection::Quarantined(record) => {
                    if let Some(bytes) = decode_sha256(&record.key_sha256) {
                        manifest.remove(&bytes);
                        manifest_dirty = true;
                        self.remove_sidecars(&record.key_sha256)?;
                    }
                    report.quarantined.push(record);
                }
                Inspection::Skipped => return Ok(()),
            }
            report.checked += 1;
            Ok(())
        })?;
        let artifact_ext = self.active_artifact_extension();
        for bucket in ArtifactBucket::ALL {
            for_each_dir_entry(&self.artifact_bucket_dir(bucket), |file| {
                if entry_digest_for_ext(&file.name, artifact_ext).is_none() {
                    return Ok(());
                }
                match self.inspect_artifact_file(bucket, &file)? {
                    Inspection::Current(_) => {
                        report.valid += 1;
                    }
                    Inspection::OtherEngine(_) => {
                        report.other_engine += 1;
                    }
                    Inspection::Quarantined(record) => {
                        if let Some(bytes) = decode_sha256(&record.key_sha256) {
                            manifest.remove(&bytes);
                            manifest_dirty = true;
                        }
                        report.quarantined.push(record);
                    }
                    Inspection::Skipped => return Ok(()),
                }
                report.checked += 1;
                Ok(())
            })?;
        }
        report
            .quarantined
            .sort_by(|left, right| left.key_sha256.cmp(&right.key_sha256));
        self.verify_sidecars(&valid_digests)?;
        if manifest_dirty {
            self.save_manifest_locked(&manifest)?;
        }
        Ok(report)
    }

    pub fn prune(&self) -> Result<CachePruneReport, DocsightError> {
        let removed_quarantined_files = remove_files(&self.quarantine)?;
        let removed_temporary_files = self.remove_stale_temporary_files(false)?;
        let mut removed_other_engine_entries = 0;
        let mut quarantined = Vec::new();
        let entry_ext = self.active_entry_extension();
        for_each_dir_entry(&self.entries, |file| {
            if is_legacy_entry_name(&file.name) {
                if let Some(record) = self.quarantine_legacy_file(&file)? {
                    quarantined.push(record);
                }
                return Ok(());
            }
            if entry_digest_for_ext(&file.name, entry_ext).is_none() {
                return Ok(());
            }
            match self.inspect_file(&file)? {
                Inspection::Current(_) | Inspection::Skipped => {}
                Inspection::OtherEngine(_) => {
                    if remove_if_present(&file.path)? {
                        removed_other_engine_entries += 1;
                    }
                    if let Some(digest) = entry_digest_for_ext(&file.name, entry_ext) {
                        self.remove_sidecars(&digest)?;
                    }
                }
                Inspection::Quarantined(record) => {
                    self.remove_sidecars(&record.key_sha256)?;
                    quarantined.push(record);
                }
            }
            Ok(())
        })?;
        let artifact_ext = self.active_artifact_extension();
        for bucket in ArtifactBucket::ALL {
            for_each_dir_entry(&self.artifact_bucket_dir(bucket), |file| {
                if entry_digest_for_ext(&file.name, artifact_ext).is_none() {
                    return Ok(());
                }
                match self.inspect_artifact_file(bucket, &file)? {
                    Inspection::Current(_) | Inspection::Skipped => {}
                    Inspection::OtherEngine(_) => {
                        if remove_if_present(&file.path)? {
                            removed_other_engine_entries += 1;
                        }
                    }
                    Inspection::Quarantined(record) => {
                        quarantined.push(record);
                    }
                }
                Ok(())
            })?;
        }
        quarantined.sort_by(|left, right| left.key_sha256.cmp(&right.key_sha256));
        let evicted_entries = self.reconcile_and_enforce_limits()?;
        Ok(CachePruneReport {
            removed_quarantined_files,
            removed_temporary_files,
            removed_other_engine_entries,
            quarantined,
            evicted_entries,
        })
    }

    pub fn clear(&self) -> Result<CacheClearReport, DocsightError> {
        let _lock = self.lock_manifest()?;
        let mut removed_entries = remove_files(&self.entries)?;
        for bucket in ArtifactBucket::ALL {
            removed_entries =
                removed_entries.saturating_add(remove_files(&self.artifact_bucket_dir(bucket))?);
        }
        let _ = remove_files(&self.indexes)?;
        let removed_quarantined_files = remove_files(&self.quarantine)?;
        let removed_temporary_files = self.remove_stale_temporary_files(true)?;
        remove_if_present(&self.manifest_path)?;
        Ok(CacheClearReport {
            removed_entries,
            removed_quarantined_files,
            removed_temporary_files,
        })
    }

    fn ensure_disk_space_locked(
        &self,
        manifest: &mut CacheManifest,
        needed_bytes: u64,
        evicted: &mut u64,
    ) -> Result<Option<StoreOutcome>, DocsightError> {
        let Some(probe) = self.pressure_probe.as_ref() else {
            return Ok(None);
        };
        let Some(snapshot) = probe.disk_snapshot(&self.entries) else {
            return Ok(None);
        };
        let mut available = snapshot.available_bytes;
        while available < needed_bytes {
            let Some((oldest_digest, entry_size)) = manifest.pop_oldest() else {
                return Ok(Some(StoreOutcome::ExceedsLimit));
            };
            let digest_hex = hex(&oldest_digest);
            if self.remove_digest_everywhere(&digest_hex)? > 0 {
                *evicted = evicted.saturating_add(1);
                available = available.saturating_add(entry_size);
            }
        }
        Ok(None)
    }

    fn store_validated_entry(
        &self,
        digest_bytes: [u8; 32],
        digest: &str,
        document: &Document,
        bytes: &[u8],
    ) -> Result<StoreOutcome, DocsightError> {
        let entry_path = self.entry_path(digest);
        let search_path = self.search_sidecar_path(digest);
        let spatial_path = self.spatial_sidecar_path(digest);
        let _lock = self.lock_manifest()?;
        let mut manifest = self.load_manifest_locked()?;
        let mut evicted = 0_u64;
        if let Some(outcome) =
            self.ensure_disk_space_locked(&mut manifest, bytes.len() as u64, &mut evicted)?
        {
            if evicted > 0 {
                self.save_manifest_locked(&manifest)?;
            }
            return Ok(outcome);
        }
        let search_replace =
            self.sidecar_needs_rebuild(&search_path, &document.sha256, digest_bytes, true);
        if search_replace.0 {
            let staging = self.temporary.join(STAGING_SEARCH_FILE);
            self.write_sidecar_staged_locked(
                &staging,
                &search_path,
                search_replace.1,
                EnvelopePurpose::SearchSidecar,
                digest_bytes,
                |writer| SearchSidecarIndex::build(document)?.write_to(writer),
            )?;
        }
        let spatial_replace =
            self.sidecar_needs_rebuild(&spatial_path, &document.sha256, digest_bytes, false);
        if spatial_replace.0 {
            let staging = self.temporary.join(STAGING_SPATIAL_FILE);
            self.write_sidecar_staged_locked(
                &staging,
                &spatial_path,
                spatial_replace.1,
                EnvelopePurpose::SpatialSidecar,
                digest_bytes,
                |writer| SpatialSidecarIndex::build(document)?.write_to(writer),
            )?;
        }
        let outcome = self.publish_staged_bytes_locked(STAGING_ENTRY_FILE, &entry_path, bytes)?;
        let (existed, changed) = manifest.touch(digest_bytes);
        let mut dirty = changed;
        if !existed {
            manifest.upsert(digest_bytes, bytes.len() as u64);
            dirty = true;
        }
        evicted = evicted.saturating_add(self.apply_evictions(&mut manifest)?);
        if dirty || evicted > 0 {
            self.save_manifest_locked(&manifest)?;
        }
        drop(_lock);
        self.remove_stale_temporary_files(false)?;
        Ok(outcome)
    }

    fn sidecar_needs_rebuild(
        &self,
        path: &Path,
        expected_doc_sha256: &str,
        expected_digest: [u8; 32],
        is_search: bool,
    ) -> (bool, bool) {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(_) => return (true, false),
        };
        if !metadata.file_type().is_file() {
            return (true, true);
        }
        let purpose = if is_search {
            EnvelopePurpose::SearchSidecar
        } else {
            EnvelopePurpose::SpatialSidecar
        };
        let Ok(source) = self.open_sidecar_byte_source(path, purpose, expected_digest) else {
            return (true, true);
        };
        let valid = if is_search {
            SearchSidecarReader::open(source)
                .and_then(|reader| {
                    reader.verify_document_sha256(expected_doc_sha256)?;
                    reader.verify_checksum()
                })
                .is_ok()
        } else {
            SpatialSidecarReader::open(source)
                .and_then(|reader| {
                    reader.verify_document_sha256(expected_doc_sha256)?;
                    reader.verify_checksum()
                })
                .is_ok()
        };
        (!valid, !valid)
    }

    fn write_sidecar_staged_locked(
        &self,
        staging_path: &Path,
        target: &Path,
        replace_existing: bool,
        purpose: EnvelopePurpose,
        key_digest: [u8; 32],
        write: impl FnOnce(&mut BufWriter<&mut File>) -> Result<u64, DocsightError>,
    ) -> Result<StoreOutcome, DocsightError> {
        let io_error = |path: &Path, source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        };
        remove_if_present(staging_path)?;
        if let Some(master_key) = &self.master_key {
            let mut plain_file = tempfile::tempfile_in(&self.temporary)
                .map_err(|source| io_error(&self.temporary, source))?;
            let plain_len = {
                let mut writer = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, &mut plain_file);
                let len = write(&mut writer)?;
                writer
                    .flush()
                    .map_err(|source| io_error(&self.temporary, source))?;
                len
            };
            plain_file
                .seek(SeekFrom::Start(0))
                .map_err(|source| io_error(&self.temporary, source))?;
            let seal_result = seal_file_to_staging(
                master_key,
                purpose,
                key_digest,
                &mut plain_file,
                plain_len,
                staging_path,
            );
            if let Err(error) = seal_result {
                let _ = remove_if_present(staging_path);
                return Err(error);
            }
        } else {
            let mut options = File::options();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(staging_path)
                .map_err(|source| io_error(staging_path, source))?;
            let write_result = {
                let mut writer = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, &mut file);
                write(&mut writer).and_then(|_| {
                    writer
                        .flush()
                        .map_err(|source| io_error(staging_path, source))
                })
            };
            if let Err(error) = write_result {
                let _ = remove_if_present(staging_path);
                return Err(error);
            }
            file.sync_all()
                .map_err(|source| io_error(staging_path, source))?;
        }
        if replace_existing {
            fs::rename(staging_path, target).map_err(|source| io_error(target, source))?;
            Ok(StoreOutcome::Stored)
        } else {
            self.publish_staged_file_locked(staging_path, target)
        }
    }

    fn open_sidecar_byte_source(
        &self,
        path: &Path,
        purpose: EnvelopePurpose,
        expected_digest: [u8; 32],
    ) -> Result<Arc<dyn docsight_core::ByteSource>, DocsightError> {
        if let Some(master_key) = &self.master_key {
            let mut file = File::open(path).map_err(|source| DocsightError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            let (_, mut plain_file) = open_envelope_stream_to_tempfile(
                master_key,
                purpose,
                Some(expected_digest),
                &mut file,
                &self.temporary,
            )?;
            let mut plain = Vec::new();
            plain_file
                .read_to_end(&mut plain)
                .map_err(|source| DocsightError::Io {
                    path: path.to_path_buf(),
                    source,
                })?;
            Ok(Arc::new(MemByteSource::new(plain)))
        } else {
            let source = FileByteSource::open(path).map_err(|source| DocsightError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            Ok(Arc::new(source))
        }
    }

    fn open_sidecar_reader<T>(
        &self,
        path: &Path,
        digest: &str,
        label: &str,
        purpose: EnvelopePurpose,
        open: impl FnOnce(Arc<dyn docsight_core::ByteSource>) -> Result<T, DocsightError>,
    ) -> Result<SidecarLookup<T>, DocsightError> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(SidecarLookup::Miss);
            }
            Err(source) => {
                return Err(DocsightError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        if !metadata.file_type().is_file() {
            let record =
                self.quarantine_sidecar(path, digest, label, QuarantineReason::NotRegularFile)?;
            return Ok(SidecarLookup::Quarantined(record));
        }
        let expected_digest =
            decode_sha256(digest).ok_or_else(|| DocsightError::InvalidArgument {
                message: "sidecar digest is invalid".to_owned(),
            })?;
        let source = match self.open_sidecar_byte_source(path, purpose, expected_digest) {
            Ok(source) => source,
            Err(DocsightError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(SidecarLookup::Miss);
            }
            Err(DocsightError::VerificationFailed { .. }) => {
                let record = self.quarantine_sidecar(
                    path,
                    digest,
                    label,
                    QuarantineReason::Entry(EntryRejection::PayloadDigest),
                )?;
                return Ok(SidecarLookup::Quarantined(record));
            }
            Err(error) => return Err(error),
        };
        match open(source) {
            Ok(reader) => Ok(SidecarLookup::Hit(reader)),
            Err(_) => {
                let record = self.quarantine_sidecar(
                    path,
                    digest,
                    label,
                    QuarantineReason::Entry(EntryRejection::InvalidPayload),
                )?;
                Ok(SidecarLookup::Quarantined(record))
            }
        }
    }

    fn quarantine_sidecar(
        &self,
        path: &Path,
        digest: &str,
        label: &str,
        reason: QuarantineReason,
    ) -> Result<QuarantineRecord, DocsightError> {
        let target = self
            .quarantine
            .join(format!("{digest}.{label}.{}.bin", reason.code()));
        match fs::rename(path, &target) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(DocsightError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
        self.trim_quarantine()?;
        Ok(QuarantineRecord {
            key_sha256: digest.to_owned(),
            reason,
        })
    }

    fn verify_sidecars(
        &self,
        valid_entries: &BTreeMap<String, String>,
    ) -> Result<(), DocsightError> {
        let search_suffix = format!(".{}", self.active_search_sidecar_extension());
        let spatial_suffix = format!(".{}", self.active_spatial_sidecar_extension());
        for_each_dir_entry(&self.indexes, |file| {
            if let Some(digest) = file.name.strip_suffix(&search_suffix) {
                if !is_sha256(digest) {
                    return Ok(());
                }
                let Some(expected_doc) = valid_entries.get(digest) else {
                    remove_if_present(&file.path)?;
                    return Ok(());
                };
                if !file.regular {
                    self.quarantine_sidecar(
                        &file.path,
                        digest,
                        "search",
                        QuarantineReason::NotRegularFile,
                    )?;
                    return Ok(());
                }
                let valid = decode_sha256(digest).is_some_and(|expected_digest| {
                    self.open_sidecar_byte_source(
                        &file.path,
                        EnvelopePurpose::SearchSidecar,
                        expected_digest,
                    )
                    .and_then(|source| {
                        SearchSidecarReader::open(source).and_then(|reader| {
                            reader.verify_document_sha256(expected_doc)?;
                            reader.verify_checksum()
                        })
                    })
                    .is_ok()
                });
                if !valid {
                    self.quarantine_sidecar(
                        &file.path,
                        digest,
                        "search",
                        QuarantineReason::Entry(EntryRejection::InvalidPayload),
                    )?;
                }
            } else if let Some(digest) = file.name.strip_suffix(&spatial_suffix) {
                if !is_sha256(digest) {
                    return Ok(());
                }
                let Some(expected_doc) = valid_entries.get(digest) else {
                    remove_if_present(&file.path)?;
                    return Ok(());
                };
                if !file.regular {
                    self.quarantine_sidecar(
                        &file.path,
                        digest,
                        "spatial",
                        QuarantineReason::NotRegularFile,
                    )?;
                    return Ok(());
                }
                let valid = decode_sha256(digest).is_some_and(|expected_digest| {
                    self.open_sidecar_byte_source(
                        &file.path,
                        EnvelopePurpose::SpatialSidecar,
                        expected_digest,
                    )
                    .and_then(|source| {
                        SpatialSidecarReader::open(source).and_then(|reader| {
                            reader.verify_document_sha256(expected_doc)?;
                            reader.verify_checksum()
                        })
                    })
                    .is_ok()
                });
                if !valid {
                    self.quarantine_sidecar(
                        &file.path,
                        digest,
                        "spatial",
                        QuarantineReason::Entry(EntryRejection::InvalidPayload),
                    )?;
                }
            }
            Ok(())
        })
    }

    fn lookup_stream<T>(
        &self,
        key: &CacheKey,
        accept: &dyn Fn(BufReader<File>) -> Result<T, EntryRejection>,
    ) -> Result<Found<T>, DocsightError> {
        self.require_engine(key)?;
        let digest_bytes = key.digest_bytes();
        let digest = hex(&digest_bytes);
        let path = self.entry_path(&digest);
        for _ in 0..MAX_LOOKUP_ATTEMPTS {
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return self.check_legacy_entry(&digest);
                }
                Err(source) => return Err(DocsightError::Io { path, source }),
            };
            let outcome = if !metadata.file_type().is_file() {
                self.quarantine_file(&path, &digest, Evidence::NotRegularFile)?
            } else if self.max_bytes.is_some_and(|cap| metadata.len() > cap) {
                self.quarantine_file(&path, &digest, Evidence::Oversized)?
            } else {
                let mut file = match File::open(&path) {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Ok(Found::Miss);
                    }
                    Err(source) => return Err(DocsightError::Io { path, source }),
                };
                let size_bytes = metadata.len();
                let result = if let Some(master_key) = &self.master_key {
                    match open_envelope_stream_to_tempfile(
                        master_key,
                        EnvelopePurpose::IrEntry,
                        Some(digest_bytes),
                        &mut file,
                        &self.temporary,
                    ) {
                        Ok((_, plain_file)) => accept(BufReader::with_capacity(
                            DEFAULT_IO_WINDOW_BYTES,
                            plain_file,
                        )),
                        Err(DocsightError::VerificationFailed { .. }) => {
                            Err(EntryRejection::PayloadDigest)
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    accept(BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, file))
                };
                match result {
                    Ok(value) => {
                        self.record_access(digest_bytes, size_bytes)?;
                        return Ok(Found::Hit(value));
                    }
                    Err(rejection) => {
                        let Some((observed_len, observed_sha)) = stream_file_sha256(&path)? else {
                            return Ok(Found::Miss);
                        };
                        self.quarantine_file(
                            &path,
                            &digest,
                            Evidence::Digest(observed_len, observed_sha, rejection),
                        )?
                    }
                }
            };
            if let Quarantine::Moved(record) = outcome {
                self.remove_from_manifest(&digest_bytes)?;
                self.remove_sidecars(&digest)?;
                return Ok(Found::Quarantined(record));
            }
        }
        Err(DocsightError::BackendFailure {
            backend: "docsight-cache".to_owned(),
            message: format!(
                "cache entry {digest} changed {MAX_LOOKUP_ATTEMPTS} times while it was being validated"
            ),
        })
    }

    fn lookup_entry(&self, key: &CacheKey) -> Result<Found<Vec<u8>>, DocsightError> {
        self.require_engine(key)?;
        let digest_bytes = key.digest_bytes();
        let digest = hex(&digest_bytes);
        let path = self.entry_path(&digest);
        for _ in 0..MAX_LOOKUP_ATTEMPTS {
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return self.check_legacy_entry(&digest);
                }
                Err(source) => return Err(DocsightError::Io { path, source }),
            };
            let outcome = if !metadata.file_type().is_file() {
                self.quarantine_file(&path, &digest, Evidence::NotRegularFile)?
            } else if self.max_bytes.is_some_and(|cap| metadata.len() > cap) {
                self.quarantine_file(&path, &digest, Evidence::Oversized)?
            } else {
                let file = match File::open(&path) {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Ok(Found::Miss);
                    }
                    Err(source) => return Err(DocsightError::Io { path, source }),
                };
                let mut bytes = Vec::new();
                let open_len = file
                    .metadata()
                    .map_err(|source| DocsightError::Io {
                        path: path.clone(),
                        source,
                    })?
                    .len();
                if self.max_bytes.is_some_and(|cap| open_len > cap) {
                    self.quarantine_file(&path, &digest, Evidence::Oversized)?
                } else {
                    let read_limit = self.max_bytes.unwrap_or(u64::MAX);
                    if open_len > 0
                        && let Ok(expected) = usize::try_from(open_len)
                    {
                        bytes.try_reserve_exact(expected).map_err(|_| {
                            DocsightError::ResourceLimit {
                                resource: "cache file bytes".to_owned(),
                                limit: read_limit,
                            }
                        })?;
                    }
                    if let Some(cap) = self.max_bytes {
                        file.take(cap.saturating_add(1))
                            .read_to_end(&mut bytes)
                            .map_err(|source| DocsightError::Io {
                                path: path.clone(),
                                source,
                            })?;
                    } else {
                        let mut file = file;
                        file.read_to_end(&mut bytes)
                            .map_err(|source| DocsightError::Io {
                                path: path.clone(),
                                source,
                            })?;
                    }
                    if self.max_bytes.is_some_and(|cap| bytes.len() as u64 > cap) {
                        self.quarantine_file(&path, &digest, Evidence::Oversized)?
                    } else {
                        match verify_entry_from_reader(io::Cursor::new(&bytes), key) {
                            Ok(_) => {
                                self.record_access(digest_bytes, bytes.len() as u64)?;
                                return Ok(Found::Hit(bytes));
                            }
                            Err(rejection) => {
                                let observed_sha: [u8; 32] = Sha256::digest(&bytes).into();
                                self.quarantine_file(
                                    &path,
                                    &digest,
                                    Evidence::Digest(bytes.len() as u64, observed_sha, rejection),
                                )?
                            }
                        }
                    }
                }
            };
            if let Quarantine::Moved(record) = outcome {
                self.remove_from_manifest(&digest_bytes)?;
                self.remove_sidecars(&digest)?;
                return Ok(Found::Quarantined(record));
            }
        }
        Err(DocsightError::BackendFailure {
            backend: "docsight-cache".to_owned(),
            message: format!(
                "cache entry {digest} changed {MAX_LOOKUP_ATTEMPTS} times while it was being validated"
            ),
        })
    }

    fn check_legacy_entry<T>(&self, digest: &str) -> Result<Found<T>, DocsightError> {
        let legacy_path = self
            .entries
            .join(format!("{digest}.{LEGACY_ENTRY_EXTENSION}"));
        match fs::symlink_metadata(&legacy_path) {
            Ok(_) => {
                let reason = QuarantineReason::Entry(EntryRejection::InvalidHeader);
                let target = self.quarantine.join(format!(
                    "{digest}.{}.{LEGACY_ENTRY_EXTENSION}",
                    reason.code()
                ));
                match fs::rename(&legacy_path, &target) {
                    Ok(()) => {
                        self.trim_quarantine()?;
                        Ok(Found::Quarantined(QuarantineRecord {
                            key_sha256: digest.to_owned(),
                            reason,
                        }))
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Found::Miss),
                    Err(source) => Err(DocsightError::Io {
                        path: legacy_path,
                        source,
                    }),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Found::Miss),
            Err(source) => Err(DocsightError::Io {
                path: legacy_path,
                source,
            }),
        }
    }

    fn quarantine_legacy_file(
        &self,
        file: &DirEntryInfo,
    ) -> Result<Option<QuarantineRecord>, DocsightError> {
        let digest = file
            .name
            .strip_suffix(&format!(".{LEGACY_ENTRY_EXTENSION}"))
            .unwrap_or(&file.name)
            .to_owned();
        let reason = QuarantineReason::Entry(EntryRejection::InvalidHeader);
        let target = self.quarantine.join(format!(
            "{digest}.{}.{LEGACY_ENTRY_EXTENSION}",
            reason.code()
        ));
        match fs::rename(&file.path, &target) {
            Ok(()) => {
                self.trim_quarantine()?;
                Ok(Some(QuarantineRecord {
                    key_sha256: digest,
                    reason,
                }))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(DocsightError::Io {
                path: file.path.clone(),
                source,
            }),
        }
    }

    fn require_engine(&self, key: &CacheKey) -> Result<(), DocsightError> {
        if key.engine == self.engine && key.is_well_formed() {
            return Ok(());
        }
        Err(DocsightError::InvalidArgument {
            message: "cache key does not belong to the engine that opened the cache".to_owned(),
        })
    }

    fn require_artifact_engine(&self, key: &ArtifactCacheKey) -> Result<(), DocsightError> {
        if key.engine == self.engine && key.is_well_formed() {
            return Ok(());
        }
        Err(DocsightError::InvalidArgument {
            message: "artifact cache key does not belong to the engine that opened the cache"
                .to_owned(),
        })
    }

    fn active_entry_extension(&self) -> &'static str {
        if self.master_key.is_some() {
            ENCRYPTED_ENTRY_EXTENSION
        } else {
            ENTRY_EXTENSION
        }
    }

    fn active_search_sidecar_extension(&self) -> &'static str {
        if self.master_key.is_some() {
            ENCRYPTED_SEARCH_SIDECAR_EXTENSION
        } else {
            SEARCH_SIDECAR_EXTENSION
        }
    }

    fn active_spatial_sidecar_extension(&self) -> &'static str {
        if self.master_key.is_some() {
            ENCRYPTED_SPATIAL_SIDECAR_EXTENSION
        } else {
            SPATIAL_SIDECAR_EXTENSION
        }
    }

    fn active_artifact_extension(&self) -> &'static str {
        if self.master_key.is_some() {
            ENCRYPTED_ARTIFACT_EXTENSION
        } else {
            ARTIFACT_EXTENSION
        }
    }

    fn entry_path(&self, digest: &str) -> PathBuf {
        self.entries
            .join(format!("{digest}.{}", self.active_entry_extension()))
    }

    fn artifact_bucket_dir(&self, bucket: ArtifactBucket) -> PathBuf {
        self.artifacts.join(bucket.dir_name())
    }

    fn artifact_path(&self, bucket: ArtifactBucket, digest: &str) -> PathBuf {
        self.artifact_bucket_dir(bucket)
            .join(format!("{digest}.{}", self.active_artifact_extension()))
    }

    fn search_sidecar_path(&self, digest: &str) -> PathBuf {
        self.indexes.join(format!(
            "{digest}.{}",
            self.active_search_sidecar_extension()
        ))
    }

    fn spatial_sidecar_path(&self, digest: &str) -> PathBuf {
        self.indexes.join(format!(
            "{digest}.{}",
            self.active_spatial_sidecar_extension()
        ))
    }

    fn remove_sidecars(&self, digest: &str) -> Result<(), DocsightError> {
        remove_if_present(&self.search_sidecar_path(digest))?;
        remove_if_present(&self.spatial_sidecar_path(digest))?;
        Ok(())
    }

    fn remove_digest_everywhere(&self, digest: &str) -> Result<u64, DocsightError> {
        let mut removed = 0_u64;
        if remove_if_present(&self.entry_path(digest))? {
            removed = removed.saturating_add(1);
        }
        self.remove_sidecars(digest)?;
        for bucket in ArtifactBucket::ALL {
            if remove_if_present(&self.artifact_path(bucket, digest))? {
                removed = removed.saturating_add(1);
            }
        }
        Ok(removed)
    }

    fn probe_entry_file(&self, path: &Path) -> Option<(CacheKey, EntryProducer)> {
        if let Some(master_key) = &self.master_key {
            let mut file = File::open(path).ok()?;
            let (_, plain_file) = open_envelope_stream_to_tempfile(
                master_key,
                EnvelopePurpose::IrEntry,
                None,
                &mut file,
                &self.temporary,
            )
            .ok()?;
            probe_header_from_reader(BufReader::with_capacity(
                DEFAULT_IO_WINDOW_BYTES,
                plain_file,
            ))
        } else {
            probe_file(path)
        }
    }

    fn probe_artifact_file(&self, path: &Path) -> Option<ArtifactCacheKey> {
        if let Some(master_key) = &self.master_key {
            let mut file = File::open(path).ok()?;
            let (_, plain_file) = open_envelope_stream_to_tempfile(
                master_key,
                EnvelopePurpose::ArtifactEntry,
                None,
                &mut file,
                &self.temporary,
            )
            .ok()?;
            let mut reader = BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, plain_file);
            probe_artifact_header(&mut reader)
        } else {
            let file = File::open(path).ok()?;
            let mut reader = BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, file);
            probe_artifact_header(&mut reader)
        }
    }

    fn inspect_artifact_file(
        &self,
        bucket: ArtifactBucket,
        file: &DirEntryInfo,
    ) -> Result<Inspection, DocsightError> {
        let ext = self.active_artifact_extension();
        let digest = entry_digest_for_ext(&file.name, ext).unwrap_or_else(|| file.name.clone());
        let outcome = if !file.regular {
            self.quarantine_artifact_file(&file.path, bucket, &digest, Evidence::NotRegularFile)?
        } else if self.max_bytes.is_some_and(|cap| file.bytes > cap) {
            self.quarantine_artifact_file(&file.path, bucket, &digest, Evidence::Oversized)?
        } else {
            let mut opened = match File::open(&file.path) {
                Ok(opened) => opened,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Inspection::Skipped);
                }
                Err(source) => {
                    return Err(DocsightError::Io {
                        path: file.path.clone(),
                        source,
                    });
                }
            };
            let verified = if let Some(master_key) = &self.master_key {
                match open_envelope_stream_to_tempfile(
                    master_key,
                    EnvelopePurpose::ArtifactEntry,
                    decode_sha256(&digest),
                    &mut opened,
                    &self.temporary,
                ) {
                    Ok((_, plain_file)) => {
                        let mut reader =
                            BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, plain_file);
                        verify_artifact_stream(&mut reader, None)
                    }
                    Err(DocsightError::VerificationFailed { .. }) => {
                        Err(EntryRejection::PayloadDigest)
                    }
                    Err(error) => return Err(error),
                }
            } else {
                let mut reader = BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, opened);
                verify_artifact_stream(&mut reader, None)
            };
            let evidence = match verified {
                Ok(header) if header.key.bucket != bucket || header.key.digest() != digest => {
                    let Some((observed_len, observed_sha)) = stream_file_sha256(&file.path)? else {
                        return Ok(Inspection::Skipped);
                    };
                    Evidence::Mismatched(observed_len, observed_sha)
                }
                Ok(header) if header.key.engine != self.engine => {
                    return Ok(Inspection::OtherEngine(String::new()));
                }
                Ok(_) => return Ok(Inspection::Current(String::new())),
                Err(rejection) => {
                    let Some((observed_len, observed_sha)) = stream_file_sha256(&file.path)? else {
                        return Ok(Inspection::Skipped);
                    };
                    Evidence::Digest(observed_len, observed_sha, rejection)
                }
            };
            self.quarantine_artifact_file(&file.path, bucket, &digest, evidence)?
        };
        Ok(match outcome {
            Quarantine::Moved(record) => Inspection::Quarantined(record),
            Quarantine::Changed => Inspection::Skipped,
        })
    }

    fn inspect_file(&self, file: &DirEntryInfo) -> Result<Inspection, DocsightError> {
        let entry_ext = self.active_entry_extension();
        let digest =
            entry_digest_for_ext(&file.name, entry_ext).unwrap_or_else(|| file.name.clone());
        let outcome = if !file.regular {
            self.quarantine_file(&file.path, &digest, Evidence::NotRegularFile)?
        } else if self.max_bytes.is_some_and(|cap| file.bytes > cap) {
            self.quarantine_file(&file.path, &digest, Evidence::Oversized)?
        } else {
            let mut opened = match File::open(&file.path) {
                Ok(opened) => opened,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Inspection::Skipped);
                }
                Err(source) => {
                    return Err(DocsightError::Io {
                        path: file.path.clone(),
                        source,
                    });
                }
            };
            let result = if let Some(master_key) = &self.master_key {
                match open_envelope_stream_to_tempfile(
                    master_key,
                    EnvelopePurpose::IrEntry,
                    decode_sha256(&digest),
                    &mut opened,
                    &self.temporary,
                ) {
                    Ok((_, plain_file)) => inspect_untrusted_entry_from_reader(
                        BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, plain_file),
                    ),
                    Err(DocsightError::VerificationFailed { .. }) => {
                        Err(Box::new(crate::entry::EntryInspectionFailure {
                            key: None,
                            rejection: EntryRejection::PayloadDigest,
                        }))
                    }
                    Err(error) => return Err(error),
                }
            } else {
                inspect_untrusted_entry_from_reader(BufReader::with_capacity(
                    DEFAULT_IO_WINDOW_BYTES,
                    opened,
                ))
            };
            let rejection = match result {
                Ok((key, _)) if key.digest()? != digest => {
                    let Some((observed_len, observed_sha)) = stream_file_sha256(&file.path)? else {
                        return Ok(Inspection::Skipped);
                    };
                    Evidence::Mismatched(observed_len, observed_sha)
                }
                Ok((key, _)) if key.engine != self.engine => {
                    return Ok(Inspection::OtherEngine(key.document_sha256));
                }
                Ok((key, _)) => return Ok(Inspection::Current(key.document_sha256)),
                Err(error) => match (error.key, error.rejection) {
                    (Some(key), _) if key.digest()? != digest => {
                        let Some((observed_len, observed_sha)) = stream_file_sha256(&file.path)?
                        else {
                            return Ok(Inspection::Skipped);
                        };
                        Evidence::Mismatched(observed_len, observed_sha)
                    }
                    (Some(key), _) if key.engine != self.engine => {
                        return Ok(Inspection::OtherEngine(key.document_sha256));
                    }
                    (_, rejection) => {
                        let Some((observed_len, observed_sha)) = stream_file_sha256(&file.path)?
                        else {
                            return Ok(Inspection::Skipped);
                        };
                        Evidence::Digest(observed_len, observed_sha, rejection)
                    }
                },
            };
            self.quarantine_file(&file.path, &digest, rejection)?
        };
        Ok(match outcome {
            Quarantine::Moved(record) => Inspection::Quarantined(record),
            Quarantine::Changed => Inspection::Skipped,
        })
    }

    fn quarantine_artifact_file(
        &self,
        path: &Path,
        bucket: ArtifactBucket,
        digest: &str,
        evidence: Evidence,
    ) -> Result<Quarantine, DocsightError> {
        let (reason, unchanged) = self.evaluate_quarantine_evidence(path, evidence)?;
        if !unchanged {
            return Ok(Quarantine::Changed);
        }
        let target = self.quarantine.join(format!(
            "{}.{digest}.{}.{}",
            bucket.dir_name(),
            reason.code(),
            self.active_artifact_extension()
        ));
        match fs::rename(path, &target) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Quarantine::Changed);
            }
            Err(source) => {
                return Err(DocsightError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
        self.trim_quarantine()?;
        Ok(Quarantine::Moved(QuarantineRecord {
            key_sha256: digest.to_owned(),
            reason,
        }))
    }

    fn evaluate_quarantine_evidence(
        &self,
        path: &Path,
        evidence: Evidence,
    ) -> Result<(QuarantineReason, bool), DocsightError> {
        Ok(match evidence {
            Evidence::NotRegularFile => (
                QuarantineReason::NotRegularFile,
                fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.file_type().is_file()),
            ),
            Evidence::Oversized => (
                QuarantineReason::Oversized,
                fs::symlink_metadata(path).is_ok_and(|metadata| {
                    metadata.file_type().is_file()
                        && self.max_bytes.is_some_and(|cap| metadata.len() > cap)
                }),
            ),
            Evidence::Mismatched(expected_len, expected_sha) => (
                QuarantineReason::FileNameMismatch,
                file_matches_digest(path, expected_len, expected_sha)?,
            ),
            Evidence::Digest(expected_len, expected_sha, rejection) => (
                QuarantineReason::Entry(rejection),
                file_matches_digest(path, expected_len, expected_sha)?,
            ),
        })
    }

    fn quarantine_file(
        &self,
        path: &Path,
        digest: &str,
        evidence: Evidence,
    ) -> Result<Quarantine, DocsightError> {
        let (reason, unchanged) = self.evaluate_quarantine_evidence(path, evidence)?;
        if !unchanged {
            return Ok(Quarantine::Changed);
        }
        let target = self.quarantine.join(quarantine_name_with_ext(
            digest,
            reason,
            self.active_entry_extension(),
        ));
        match fs::rename(path, &target) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Quarantine::Changed);
            }
            Err(source) => {
                return Err(DocsightError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
        self.trim_quarantine()?;
        Ok(Quarantine::Moved(QuarantineRecord {
            key_sha256: digest.to_owned(),
            reason,
        }))
    }

    fn trim_quarantine(&self) -> Result<(), DocsightError> {
        let mut files = Vec::new();
        for_each_dir_entry(&self.quarantine, |file| {
            files.push(file);
            Ok(())
        })?;
        if files.len() <= MAX_QUARANTINE_FILES {
            return Ok(());
        }
        files.sort_by(|left, right| {
            left.modified
                .cmp(&right.modified)
                .then_with(|| left.name.cmp(&right.name))
        });
        let excess = files.len() - MAX_QUARANTINE_FILES;
        for file in files.into_iter().take(excess) {
            remove_if_present(&file.path)?;
        }
        Ok(())
    }

    fn publish_staged_file_locked(
        &self,
        staging_path: &Path,
        target: &Path,
    ) -> Result<StoreOutcome, DocsightError> {
        let outcome = match fs::hard_link(staging_path, target) {
            Ok(()) => Ok(StoreOutcome::Stored),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Ok(StoreOutcome::AlreadyPresent)
            }
            Err(source) => Err(DocsightError::Io {
                path: target.to_path_buf(),
                source,
            }),
        };
        let cleanup = remove_if_present(staging_path);
        match (outcome, cleanup) {
            (Ok(value), Ok(_)) => Ok(value),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
    }

    fn publish_staged_bytes_locked(
        &self,
        staging_name: &str,
        target: &Path,
        bytes: &[u8],
    ) -> Result<StoreOutcome, DocsightError> {
        let staging_path = self.temporary.join(staging_name);
        let io_error = |path: &Path, source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        };
        remove_if_present(&staging_path)?;
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&staging_path)
            .map_err(|source| io_error(&staging_path, source))?;
        file.write_all(bytes)
            .map_err(|source| io_error(&staging_path, source))?;
        file.sync_all()
            .map_err(|source| io_error(&staging_path, source))?;
        drop(file);
        self.publish_staged_file_locked(&staging_path, target)
    }

    fn publish_replacing(&self, target: &Path, bytes: &[u8]) -> Result<(), DocsightError> {
        let temporary = self.write_temporary(bytes)?;
        temporary
            .persist(target)
            .map(|_| ())
            .map_err(|error| DocsightError::Io {
                path: target.to_path_buf(),
                source: error.error,
            })
    }

    fn write_temporary(&self, bytes: &[u8]) -> Result<tempfile::NamedTempFile, DocsightError> {
        let io_error = |source| DocsightError::Io {
            path: self.temporary.clone(),
            source,
        };
        let mut temporary = tempfile::NamedTempFile::new_in(&self.temporary).map_err(io_error)?;
        temporary.write_all(bytes).map_err(io_error)?;
        temporary.as_file().sync_all().map_err(io_error)?;
        Ok(temporary)
    }

    fn remove_stale_temporary_files(&self, all: bool) -> Result<u64, DocsightError> {
        let now = SystemTime::now();
        let mut removed = 0;
        for_each_dir_entry(&self.temporary, |file| {
            let stale = now
                .duration_since(file.modified)
                .is_ok_and(|age| age >= STALE_TEMPORARY_AGE);
            if (all || stale) && remove_if_present(&file.path)? {
                removed += 1;
            }
            Ok(())
        })?;
        Ok(removed)
    }

    fn lock_manifest(&self) -> Result<File, DocsightError> {
        let io_error = |source| DocsightError::Io {
            path: self.manifest_lock_path.clone(),
            source,
        };
        let file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.manifest_lock_path)
            .map_err(io_error)?;
        file.lock().map_err(io_error)?;
        self.cleanup_staging_locked()?;
        Ok(file)
    }

    fn cleanup_staging_locked(&self) -> Result<(), DocsightError> {
        if let Some(root) = self.manifest_path.parent() {
            remove_if_present(&root.join(MANIFEST_STAGING_FILE))?;
        }
        for name in [
            STAGING_SEARCH_FILE,
            STAGING_SPATIAL_FILE,
            STAGING_ENTRY_FILE,
            STAGING_ARTIFACT_FILE,
        ] {
            remove_if_present(&self.temporary.join(name))?;
        }
        Ok(())
    }

    fn load_manifest_locked(&self) -> Result<CacheManifest, DocsightError> {
        let metadata = match fs::symlink_metadata(&self.manifest_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let rebuilt = self.rebuild_manifest_from_disk()?;
                self.save_manifest_locked(&rebuilt)?;
                return Ok(rebuilt);
            }
            Err(source) => {
                return Err(DocsightError::Io {
                    path: self.manifest_path.clone(),
                    source,
                });
            }
        };
        if metadata.file_type().is_dir() {
            return Err(DocsightError::InvalidArgument {
                message: format!(
                    "cache manifest path {} must not be a directory",
                    self.manifest_path.display()
                ),
            });
        }
        if metadata.file_type().is_file()
            && let Ok(file) = File::open(&self.manifest_path)
            && let Some(manifest) = CacheManifest::decode_from_reader(
                BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, file),
                metadata.len(),
            )
        {
            return Ok(manifest);
        }
        let corrupt_target = self.quarantine.join("index.bin.corrupt");
        match fs::rename(&self.manifest_path, &corrupt_target) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(DocsightError::Io {
                    path: self.manifest_path.clone(),
                    source,
                });
            }
        }
        self.trim_quarantine()?;
        let rebuilt = self.rebuild_manifest_from_disk()?;
        self.save_manifest_locked(&rebuilt)?;
        Ok(rebuilt)
    }

    fn rebuild_manifest_from_disk(&self) -> Result<CacheManifest, DocsightError> {
        let mut records: Vec<(SystemTime, [u8; 32], u64)> = Vec::new();
        let entry_ext = self.active_entry_extension();
        for_each_dir_entry(&self.entries, |file| {
            if file.regular
                && let Some(digest_hex) = entry_digest_for_ext(&file.name, entry_ext)
                && let Some(digest_bytes) = decode_sha256(&digest_hex)
            {
                records.push((file.modified, digest_bytes, file.bytes));
            }
            Ok(())
        })?;
        let artifact_ext = self.active_artifact_extension();
        for bucket in ArtifactBucket::ALL {
            for_each_dir_entry(&self.artifact_bucket_dir(bucket), |file| {
                if file.regular
                    && let Some(digest_hex) = entry_digest_for_ext(&file.name, artifact_ext)
                    && let Some(digest_bytes) = decode_sha256(&digest_hex)
                {
                    records.push((file.modified, digest_bytes, file.bytes));
                }
                Ok(())
            })?;
        }
        records.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        Ok(CacheManifest::from_records(
            records.into_iter().map(|(_, digest, size)| (digest, size)),
        ))
    }

    fn save_manifest_locked(&self, manifest: &CacheManifest) -> Result<(), DocsightError> {
        let staging_path = self
            .manifest_path
            .parent()
            .map(|root| root.join(MANIFEST_STAGING_FILE))
            .ok_or_else(|| DocsightError::InvalidArgument {
                message: "cache manifest path has no parent directory".to_owned(),
            })?;
        let io_error = |path: &Path, source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        };
        let mut options = File::options();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&staging_path)
            .map_err(|source| io_error(&staging_path, source))?;
        let mut writer = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, file);
        manifest
            .encode_to(&mut writer)
            .map_err(|source| io_error(&staging_path, source))?;
        let file = writer
            .into_inner()
            .map_err(|error| io_error(&staging_path, error.into_error()))?;
        file.sync_all()
            .map_err(|source| io_error(&staging_path, source))?;
        drop(file);
        fs::rename(&staging_path, &self.manifest_path)
            .map_err(|source| io_error(&self.manifest_path, source))
    }

    fn record_access(&self, digest: [u8; 32], size_bytes: u64) -> Result<(), DocsightError> {
        let _lock = self.lock_manifest()?;
        let mut manifest = self.load_manifest_locked()?;
        let (existed, changed) = manifest.touch(digest);
        if !existed {
            manifest.upsert(digest, size_bytes);
            self.save_manifest_locked(&manifest)?;
        } else if changed {
            self.save_manifest_locked(&manifest)?;
        }
        Ok(())
    }

    fn remove_from_manifest(&self, digest: &[u8; 32]) -> Result<(), DocsightError> {
        let _lock = self.lock_manifest()?;
        let mut manifest = self.load_manifest_locked()?;
        if manifest.remove(digest).is_some() {
            self.save_manifest_locked(&manifest)?;
        }
        Ok(())
    }

    fn reconcile_and_enforce_limits(&self) -> Result<u64, DocsightError> {
        let _lock = self.lock_manifest()?;
        let mut manifest = self.rebuild_manifest_from_disk()?;
        let evicted = self.apply_evictions(&mut manifest)?;
        self.save_manifest_locked(&manifest)?;
        Ok(evicted)
    }

    fn apply_evictions(&self, manifest: &mut CacheManifest) -> Result<u64, DocsightError> {
        let over_bytes = self
            .max_bytes
            .is_some_and(|cap| manifest.total_bytes() > cap);
        let over_entries = self
            .max_entries
            .is_some_and(|cap| manifest.entry_count() as u64 > cap);
        if !over_bytes && !over_entries {
            return Ok(0);
        }
        let mut evicted = 0_u64;
        for digest_bytes in manifest.drain_over_limit(self.max_bytes, self.max_entries) {
            let digest = hex(&digest_bytes);
            if self.remove_digest_everywhere(&digest)? > 0 {
                evicted += 1;
            }
        }
        Ok(evicted)
    }
}

fn ensure_directory(path: &Path) -> Result<(), DocsightError> {
    let io_error = |source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    };
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(()),
        Ok(_) => Err(DocsightError::InvalidArgument {
            message: format!(
                "cache path {} must be a directory and not a symbolic link",
                path.display()
            ),
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(path).map_err(io_error)?;
            ensure_directory(path)
        }
        Err(source) => Err(io_error(source)),
    }
}

fn write_tag(root: &Path, temporary: &Path) -> Result<(), DocsightError> {
    let target = root.join(CACHEDIR_TAG_NAME);
    if fs::symlink_metadata(&target).is_ok() {
        return Ok(());
    }
    let io_error = |source| DocsightError::Io {
        path: target.clone(),
        source,
    };
    let mut file = tempfile::NamedTempFile::new_in(temporary).map_err(io_error)?;
    file.write_all(CACHEDIR_TAG.as_bytes()).map_err(io_error)?;
    match file.persist_noclobber(&target) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(io_error(error.error)),
    }
}

fn file_matches_digest(
    path: &Path,
    expected_len: u64,
    expected_sha: [u8; 32],
) -> Result<bool, DocsightError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(DocsightError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !metadata.file_type().is_file() || metadata.len() != expected_len {
        return Ok(false);
    }
    let Some((actual_len, actual_sha)) = stream_file_sha256(path)? else {
        return Ok(false);
    };
    Ok(actual_len == expected_len && actual_sha == expected_sha)
}

fn probe_file(path: &Path) -> Option<(CacheKey, EntryProducer)> {
    let file = File::open(path).ok()?;
    probe_header_from_reader(BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, file))
}

fn for_each_dir_entry(
    directory: &Path,
    mut visitor: impl FnMut(DirEntryInfo) -> Result<(), DocsightError>,
) -> Result<(), DocsightError> {
    let io_error = |source| DocsightError::Io {
        path: directory.to_path_buf(),
        source,
    };
    for item in fs::read_dir(directory).map_err(io_error)? {
        let item = item.map_err(io_error)?;
        let file_type = item.file_type().map_err(io_error)?;
        let path = item.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => return Err(io_error(source)),
        };
        visitor(DirEntryInfo {
            name: item.file_name().to_string_lossy().into_owned(),
            path,
            bytes: metadata.len(),
            modified: metadata.modified().map_err(io_error)?,
            regular: file_type.is_file(),
        })?;
    }
    Ok(())
}

fn remove_files(directory: &Path) -> Result<u64, DocsightError> {
    let mut removed = 0;
    for_each_dir_entry(directory, |file| {
        if remove_if_present(&file.path)? {
            removed += 1;
        }
        Ok(())
    })?;
    Ok(removed)
}

fn remove_if_present(path: &Path) -> Result<bool, DocsightError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(DocsightError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

struct CacheLayoutPaths<'a> {
    root: &'a Path,
    entries: &'a Path,
    indexes: &'a Path,
    artifacts: &'a Path,
    temporary: &'a Path,
    lock_path: &'a Path,
}

fn resolve_encryption_key(
    paths: CacheLayoutPaths<'_>,
    passphrase: Option<&SecretBytes>,
    kdf_iterations: u32,
) -> Result<Option<SecretKey>, DocsightError> {
    let CacheLayoutPaths {
        root,
        entries,
        indexes,
        artifacts,
        temporary,
        lock_path,
    } = paths;
    let meta_path = root.join(ENCRYPTION_META_FILE);
    match fs::symlink_metadata(&meta_path) {
        Ok(metadata) => {
            if !metadata.file_type().is_file() {
                return Err(DocsightError::InvalidArgument {
                    message: format!(
                        "cache encryption metadata path {} must be a regular file",
                        meta_path.display()
                    ),
                });
            }
            let Some(passphrase) = passphrase else {
                return Err(DocsightError::InvalidArgument {
                    message: "cache directory is encrypted and requires --cache-key-file"
                        .to_owned(),
                });
            };
            let meta = read_encryption_meta(&meta_path)?;
            Ok(Some(meta.verify(passphrase.as_bytes())?))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let Some(passphrase) = passphrase else {
                if has_any_encrypted_files(entries, indexes, artifacts)? {
                    return Err(DocsightError::InvalidArgument {
                        message: "cache directory contains encrypted entries and requires --cache-key-file"
                            .to_owned(),
                    });
                }
                return Ok(None);
            };
            let lock_file = File::options()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(lock_path)
                .map_err(|source| DocsightError::Io {
                    path: lock_path.to_path_buf(),
                    source,
                })?;
            lock_file.lock().map_err(|source| DocsightError::Io {
                path: lock_path.to_path_buf(),
                source,
            })?;
            if meta_path.exists() {
                let meta = read_encryption_meta(&meta_path)?;
                return Ok(Some(meta.verify(passphrase.as_bytes())?));
            }
            if has_any_encrypted_files(entries, indexes, artifacts)? {
                return Err(DocsightError::VerificationFailed {
                    message: "existing encrypted cache directory is missing encryption metadata"
                        .to_owned(),
                });
            }
            if has_any_plaintext_files(entries, indexes, artifacts)? {
                return Err(DocsightError::InvalidArgument {
                    message:
                        "existing plaintext cache directory cannot be opened with --cache-key-file"
                            .to_owned(),
                });
            }
            let (meta, master_key) = EncryptionMeta::create(passphrase.as_bytes(), kdf_iterations)?;
            let encoded = meta.encode()?;
            let staging = temporary.join(ENCRYPTION_META_STAGING_FILE);
            let _ = remove_if_present(&staging);
            let mut options = File::options();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&staging).map_err(|source| DocsightError::Io {
                path: staging.clone(),
                source,
            })?;
            file.write_all(&encoded)
                .map_err(|source| DocsightError::Io {
                    path: staging.clone(),
                    source,
                })?;
            file.sync_all().map_err(|source| DocsightError::Io {
                path: staging.clone(),
                source,
            })?;
            drop(file);
            match fs::hard_link(&staging, &meta_path) {
                Ok(()) => {
                    let _ = remove_if_present(&staging);
                    Ok(Some(master_key))
                }
                Err(link_err) if link_err.kind() == io::ErrorKind::AlreadyExists => {
                    let _ = remove_if_present(&staging);
                    let existing = read_encryption_meta(&meta_path)?;
                    Ok(Some(existing.verify(passphrase.as_bytes())?))
                }
                Err(source) => {
                    let _ = remove_if_present(&staging);
                    Err(DocsightError::Io {
                        path: meta_path,
                        source,
                    })
                }
            }
        }
        Err(source) => Err(DocsightError::Io {
            path: meta_path,
            source,
        }),
    }
}

fn read_encryption_meta(path: &Path) -> Result<EncryptionMeta, DocsightError> {
    let file = File::open(path).map_err(|source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_ENCRYPTION_META_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > MAX_ENCRYPTION_META_BYTES {
        return Err(DocsightError::VerificationFailed {
            message: "encrypted cache metadata exceeds valid length".to_owned(),
        });
    }
    EncryptionMeta::decode(&bytes)
}

fn dir_has_suffix(dir: &Path, suffixes: &[&str]) -> Result<bool, DocsightError> {
    let mut found = false;
    for_each_dir_entry(dir, |file| {
        if suffixes.iter().any(|suffix| file.name.ends_with(suffix)) {
            found = true;
        }
        Ok(())
    })?;
    Ok(found)
}

fn has_any_plaintext_files(
    entries: &Path,
    indexes: &Path,
    artifacts: &Path,
) -> Result<bool, DocsightError> {
    if dir_has_suffix(entries, &[".dscz", ".dsc"])?
        || dir_has_suffix(indexes, &[".search.bin", ".spatial.bin"])?
    {
        return Ok(true);
    }
    for bucket in ArtifactBucket::ALL {
        if dir_has_suffix(&artifacts.join(bucket.dir_name()), &[".dsab"])? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_any_encrypted_files(
    entries: &Path,
    indexes: &Path,
    artifacts: &Path,
) -> Result<bool, DocsightError> {
    if dir_has_suffix(entries, &[".dscze"])?
        || dir_has_suffix(indexes, &[".search.bine", ".spatial.bine"])?
    {
        return Ok(true);
    }
    for bucket in ArtifactBucket::ALL {
        if dir_has_suffix(&artifacts.join(bucket.dir_name()), &[".dsabe"])? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn seal_file_to_staging(
    master_key: &SecretKey,
    purpose: EnvelopePurpose,
    key_digest: [u8; 32],
    plain_file: &mut File,
    plain_len: u64,
    staging_path: &Path,
) -> Result<u64, DocsightError> {
    let io_err = |source| DocsightError::Io {
        path: staging_path.to_path_buf(),
        source,
    };
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let out_file = options.open(staging_path).map_err(io_err)?;
    let mut out = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, out_file);
    let total = match seal_envelope_stream(
        master_key, purpose, key_digest, plain_file, plain_len, &mut out,
    ) {
        Ok(total) => total,
        Err(error) => {
            drop(out);
            let _ = remove_if_present(staging_path);
            return Err(error);
        }
    };
    out.flush().map_err(io_err)?;
    let inner = out
        .into_inner()
        .map_err(|error| io_err(error.into_error()))?;
    inner.sync_all().map_err(io_err)?;
    Ok(total)
}

fn clear_extract_dir_best_effort(extract_dir: &Path) -> Result<(), DocsightError> {
    if !extract_dir.is_dir() {
        return Ok(());
    }
    let _ = remove_files(extract_dir)?;
    Ok(())
}

fn entry_digest_for_ext(name: &str, ext: &str) -> Option<String> {
    name.strip_suffix(&format!(".{ext}"))
        .filter(|stem| is_sha256(stem))
        .map(str::to_owned)
}

fn is_legacy_entry_name(name: &str) -> bool {
    name.strip_suffix(&format!(".{LEGACY_ENTRY_EXTENSION}"))
        .is_some_and(is_sha256)
}

fn quarantine_name(digest: &str, reason: QuarantineReason) -> String {
    quarantine_name_with_ext(digest, reason, ENTRY_EXTENSION)
}

fn quarantine_name_with_ext(digest: &str, reason: QuarantineReason, ext: &str) -> String {
    format!("{digest}.{}.{ext}", reason.code())
}

#[cfg(test)]
mod tests {
    use super::*;
    use docsight_core::{DiskSpaceSnapshot, SystemMemorySnapshot};

    struct FixedDiskProbe {
        available_bytes: u64,
        total_bytes: u64,
    }

    impl PressureProbe for FixedDiskProbe {
        fn memory_snapshot(&self) -> Option<SystemMemorySnapshot> {
            None
        }

        fn disk_snapshot(&self, _path: &Path) -> Option<DiskSpaceSnapshot> {
            Some(DiskSpaceSnapshot {
                available_bytes: self.available_bytes,
                total_bytes: self.total_bytes,
            })
        }
    }

    fn cache(directory: &Path) -> Result<DocumentCache, DocsightError> {
        DocumentCache::open(
            &CacheConfig {
                directory: directory.to_path_buf(),
                max_bytes: Some(1024 * 1024),
                max_entries: Some(8),
                encryption_key: None,
            },
            EngineIdentity {
                executable_sha256: "a".repeat(64),
                engine_version: "0.0.0-test".to_owned(),
                ir_schema_version: docsight_core::IR_SCHEMA_VERSION.to_owned(),
                layout_profile: "agent-fidelity-v1".to_owned(),
                layout_font_fingerprint: "fonts-test".to_owned(),
            },
        )
    }

    #[test]
    fn an_entry_replaced_during_validation_is_left_in_place() -> Result<(), DocsightError> {
        let directory = tempfile::tempdir().map_err(|source| DocsightError::Io {
            path: PathBuf::from("<temporary>"),
            source,
        })?;
        let cache = cache(directory.path())?;
        let digest = "b".repeat(64);
        let path = cache.entry_path(&digest);
        let io_error = |source| DocsightError::Io {
            path: path.clone(),
            source,
        };
        let initial = b"published by another process";
        fs::write(&path, initial).map_err(io_error)?;
        let (rejected_len, rejected_sha) = stream_file_sha256(&directory.path().join("missing"))
            .unwrap_or(None)
            .unwrap_or((27, [0x11; 32]));

        let outcome = cache.quarantine_file(
            &path,
            &digest,
            Evidence::Digest(rejected_len, rejected_sha, EntryRejection::PayloadDigest),
        )?;
        assert!(matches!(outcome, Quarantine::Changed));
        assert_eq!(fs::read(&path).map_err(io_error)?, initial);
        assert_eq!(cache.stats()?.quarantined_files, 0);

        let (actual_len, actual_sha) = stream_file_sha256(&path)?
            .ok_or_else(|| io_error(io::Error::from(io::ErrorKind::NotFound)))?;
        let outcome = cache.quarantine_file(
            &path,
            &digest,
            Evidence::Digest(actual_len, actual_sha, EntryRejection::PayloadDigest),
        )?;
        assert!(matches!(outcome, Quarantine::Moved(_)));
        assert!(!path.exists());
        assert_eq!(cache.stats()?.quarantined_files, 1);
        Ok(())
    }

    #[test]
    fn accept_entry_bytes_rejects_oversized_before_decoding() -> Result<(), DocsightError> {
        let directory = tempfile::tempdir().map_err(|source| DocsightError::Io {
            path: PathBuf::from("<temporary>"),
            source,
        })?;
        let cache = DocumentCache::open(
            &CacheConfig {
                directory: directory.path().to_path_buf(),
                max_bytes: Some(64),
                max_entries: Some(4),
                encryption_key: None,
            },
            EngineIdentity {
                executable_sha256: "a".repeat(64),
                engine_version: "0.0.0-test".to_owned(),
                ir_schema_version: docsight_core::IR_SCHEMA_VERSION.to_owned(),
                layout_profile: "agent-fidelity-v1".to_owned(),
                layout_font_fingerprint: "fonts-test".to_owned(),
            },
        )?;
        let key = CacheKey {
            schema: "docsight.cache-key/v1".to_owned(),
            artifact: "document-ir".to_owned(),
            document_sha256: "b".repeat(64),
            document_format: docsight_core::DocumentFormat::Pdf,
            engine: cache.engine().clone(),
            password_binding: None,
        };
        let oversized = vec![0xFF_u8; 128];
        assert_eq!(
            cache.accept_entry_bytes(&key, &oversized)?,
            Ok(StoreOutcome::ExceedsLimit)
        );
        assert_eq!(cache.stats()?.quarantined_files, 0);
        Ok(())
    }

    #[test]
    fn directory_manifest_fails_closed() -> Result<(), DocsightError> {
        let directory = tempfile::tempdir().map_err(|source| DocsightError::Io {
            path: PathBuf::from("<temporary>"),
            source,
        })?;
        let cache = cache(directory.path())?;
        fs::create_dir(&cache.manifest_path).map_err(|source| DocsightError::Io {
            path: cache.manifest_path.clone(),
            source,
        })?;
        assert!(matches!(
            cache.verify(),
            Err(DocsightError::InvalidArgument { .. })
        ));
        Ok(())
    }

    #[test]
    fn disk_pressure_evicts_oldest_or_rejects_when_empty() -> Result<(), DocsightError> {
        let directory = tempfile::tempdir().map_err(|source| DocsightError::Io {
            path: PathBuf::from("<temporary>"),
            source,
        })?;
        let cache = DocumentCache::open_with_pressure_probe(
            &CacheConfig {
                directory: directory.path().to_path_buf(),
                max_bytes: Some(1024 * 1024),
                max_entries: Some(8),
                encryption_key: None,
            },
            EngineIdentity {
                executable_sha256: "a".repeat(64),
                engine_version: "0.0.0-test".to_owned(),
                ir_schema_version: docsight_core::IR_SCHEMA_VERSION.to_owned(),
                layout_profile: "agent-fidelity-v1".to_owned(),
                layout_font_fingerprint: "fonts-test".to_owned(),
            },
            Arc::new(FixedDiskProbe {
                available_bytes: 10,
                total_bytes: 1000,
            }),
        )?;
        let mut manifest = CacheManifest::default();
        let mut evicted = 0_u64;
        assert_eq!(
            cache.ensure_disk_space_locked(&mut manifest, 20, &mut evicted)?,
            Some(StoreOutcome::ExceedsLimit)
        );
        assert_eq!(evicted, 0);

        let digest_hex = "c".repeat(64);
        let digest = decode_sha256(&digest_hex).ok_or_else(|| DocsightError::InvalidArgument {
            message: "test digest".to_owned(),
        })?;
        fs::write(cache.entry_path(&digest_hex), vec![0_u8; 32]).map_err(|source| {
            DocsightError::Io {
                path: cache.entry_path(&digest_hex),
                source,
            }
        })?;
        manifest.upsert(digest, 32);
        assert_eq!(
            cache.ensure_disk_space_locked(&mut manifest, 20, &mut evicted)?,
            None
        );
        assert_eq!(evicted, 1);
        assert!(!cache.entry_path(&digest_hex).exists());
        Ok(())
    }
}
