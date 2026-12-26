use crate::entry::{
    EntryProducer, EntryRejection, decode_entry, decode_untrusted_entry, encode_entry,
    inspect_untrusted_entry, probe_header, verify_and_decode_untrusted_entry, verify_entry,
};
use crate::key::{CacheKey, EngineIdentity, decode_sha256, hex, is_sha256};
use crate::manifest::CacheManifest;
use docsight_core::{
    DocsightError, Document, DocumentSource, SearchSidecarIndex, SpatialSidecarIndex,
};
use serde::Serialize;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const DEFAULT_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const DEFAULT_CACHE_MAX_ENTRIES: u64 = 4_096;
pub const ENTRY_EXTENSION: &str = "dscz";
pub const LEGACY_ENTRY_EXTENSION: &str = "dsc";
pub const SEARCH_SIDECAR_EXTENSION: &str = "search.bin";
pub const SPATIAL_SIDECAR_EXTENSION: &str = "spatial.bin";

const LAYOUT_DIRECTORY: &str = "v1";
const ENTRIES_DIRECTORY: &str = "entries";
const INDEXES_DIRECTORY: &str = "indexes";
const QUARANTINE_DIRECTORY: &str = "quarantine";
const TEMPORARY_DIRECTORY: &str = "tmp";
const MANIFEST_FILE: &str = "index.bin";
const MANIFEST_STAGING_FILE: &str = "index.bin.tmp";
const MANIFEST_LOCK_FILE: &str = "index.lock";
const STAGING_SEARCH_FILE: &str = ".staging-search";
const STAGING_SPATIAL_FILE: &str = ".staging-spatial";
const STAGING_ENTRY_FILE: &str = ".staging-entry";
const CACHEDIR_TAG_NAME: &str = "CACHEDIR.TAG";
const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This directory holds DocSight document IR cache entries.\n";
const MAX_QUARANTINE_FILES: usize = 64;
const MAX_SCANNED_FILES: usize = 100_000;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SIDECAR_BYTES: u64 = 256 * 1024 * 1024;
const STALE_TEMPORARY_AGE: Duration = Duration::from_secs(600);
const HEADER_PROBE_BYTES: u64 = 16 * 1024 + 12;
const MAX_LOOKUP_ATTEMPTS: usize = 3;
const COMPARE_CHUNK_BYTES: usize = 8 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheConfig {
    pub directory: PathBuf,
    pub max_bytes: u64,
    pub max_entries: u64,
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
    pub entries: u64,
    pub entry_bytes: u64,
    pub current_engine_entries: u64,
    pub other_engine_entries: u64,
    pub unreadable_entries: u64,
    pub in_process_entries: u64,
    pub sandbox_worker_entries: u64,
    pub quarantined_files: u64,
    pub quarantined_bytes: u64,
    pub temporary_files: u64,
    pub max_bytes: u64,
    pub max_entries: u64,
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

#[derive(Debug)]
pub struct DocumentCache {
    entries: PathBuf,
    indexes: PathBuf,
    quarantine: PathBuf,
    temporary: PathBuf,
    manifest_path: PathBuf,
    manifest_lock_path: PathBuf,
    max_bytes: u64,
    max_entries: u64,
    engine: EngineIdentity,
}

enum Found<T> {
    Hit(T),
    Miss,
    Quarantined(QuarantineRecord),
}

enum Evidence<'a> {
    NotRegularFile,
    Oversized,
    Mismatched(&'a [u8]),
    Bytes(&'a [u8], EntryRejection),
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

struct ScannedFile {
    path: PathBuf,
    name: String,
    bytes: u64,
    modified: SystemTime,
    regular: bool,
}

impl DocumentCache {
    pub fn open(config: &CacheConfig, engine: EngineIdentity) -> Result<Self, DocsightError> {
        if config.max_bytes == 0 || config.max_entries == 0 {
            return Err(DocsightError::InvalidArgument {
                message: "cache limits must be greater than zero".to_owned(),
            });
        }
        ensure_directory(&config.directory)?;
        let root = config.directory.join(LAYOUT_DIRECTORY);
        ensure_directory(&root)?;
        let entries = root.join(ENTRIES_DIRECTORY);
        let indexes = root.join(INDEXES_DIRECTORY);
        let quarantine = root.join(QUARANTINE_DIRECTORY);
        let temporary = root.join(TEMPORARY_DIRECTORY);
        for directory in [&entries, &indexes, &quarantine, &temporary] {
            ensure_directory(directory)?;
        }
        write_tag(&root, &temporary)?;
        Ok(Self {
            entries,
            indexes,
            quarantine,
            temporary,
            manifest_path: root.join(MANIFEST_FILE),
            manifest_lock_path: root.join(MANIFEST_LOCK_FILE),
            max_bytes: config.max_bytes,
            max_entries: config.max_entries,
            engine,
        })
    }

    pub fn engine(&self) -> &EngineIdentity {
        &self.engine
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    pub fn key_for(&self, source: &DocumentSource) -> CacheKey {
        CacheKey::document_ir(source, &self.engine)
    }

    pub fn get(&self, key: &CacheKey) -> Result<Lookup, DocsightError> {
        Ok(
            match self.lookup(key, &|bytes| decode_entry(bytes, key).map(Box::new))? {
                Found::Hit(document) => Lookup::Hit(document),
                Found::Miss => Lookup::Miss,
                Found::Quarantined(record) => Lookup::Quarantined(record),
            },
        )
    }

    pub fn get_entry(&self, key: &CacheKey) -> Result<EntryLookup, DocsightError> {
        Ok(match self.lookup_entry(key)? {
            Found::Hit(bytes) => EntryLookup::Hit(bytes),
            Found::Miss => EntryLookup::Miss,
            Found::Quarantined(record) => EntryLookup::Quarantined(record),
        })
    }

    pub fn get_search_index(
        &self,
        key: &CacheKey,
    ) -> Result<SidecarLookup<SearchSidecarIndex>, DocsightError> {
        self.require_engine(key)?;
        let digest = key.digest()?;
        let path = self.search_sidecar_path(&digest);
        self.load_sidecar(&path, &digest, "search", |bytes| {
            let index = SearchSidecarIndex::from_bytes(bytes)?;
            index.verify_document_sha256(&key.document_sha256)?;
            Ok(index)
        })
    }

    pub fn get_spatial_index(
        &self,
        key: &CacheKey,
    ) -> Result<SidecarLookup<SpatialSidecarIndex>, DocsightError> {
        self.require_engine(key)?;
        let digest = key.digest()?;
        let path = self.spatial_sidecar_path(&digest);
        self.load_sidecar(&path, &digest, "spatial", |bytes| {
            let index = SpatialSidecarIndex::from_bytes(bytes)?;
            index.verify_document_sha256(&key.document_sha256)?;
            Ok(index)
        })
    }

    pub fn revalidate(&self, key: &CacheKey) -> Result<Option<QuarantineRecord>, DocsightError> {
        Ok(
            match self.lookup(key, &|bytes| decode_untrusted_entry(bytes, key).map(|_| ()))? {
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
        let bytes = encode_entry(key, document, producer)?;
        if bytes.len() as u64 > self.max_bytes {
            return Ok(StoreOutcome::ExceedsLimit);
        }
        let digest_bytes = key.digest_bytes();
        let digest = hex(&digest_bytes);
        self.store_validated_entry(digest_bytes, &digest, document, &bytes)
    }

    pub fn accept_entry_bytes(
        &self,
        key: &CacheKey,
        bytes: &[u8],
    ) -> Result<Result<StoreOutcome, QuarantineRecord>, DocsightError> {
        self.require_engine(key)?;
        if bytes.len() as u64 > self.max_bytes {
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
        let entries = scan(&self.entries)?;
        let quarantine = scan(&self.quarantine)?;
        let temporary = scan(&self.temporary)?;
        let mut stats = CacheStats {
            entries: 0,
            entry_bytes: 0,
            current_engine_entries: 0,
            other_engine_entries: 0,
            unreadable_entries: 0,
            in_process_entries: 0,
            sandbox_worker_entries: 0,
            quarantined_files: quarantine.len() as u64,
            quarantined_bytes: quarantine.iter().map(|file| file.bytes).sum(),
            temporary_files: temporary.len() as u64,
            max_bytes: self.max_bytes,
            max_entries: self.max_entries,
        };
        for file in entries.iter().filter(|file| is_entry_name(&file.name)) {
            stats.entries += 1;
            stats.entry_bytes += file.bytes;
            let Some((key, producer)) = file.regular.then(|| probe_file(&file.path)).flatten()
            else {
                stats.unreadable_entries += 1;
                continue;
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
        }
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
        let mut valid_digests = std::collections::BTreeMap::new();
        for file in scan(&self.entries)? {
            if is_legacy_entry_name(&file.name) {
                if let Some(record) = self.quarantine_legacy_file(&file)? {
                    report.quarantined.push(record);
                    report.checked += 1;
                }
                continue;
            }
            if !is_entry_name(&file.name) {
                continue;
            }
            match self.inspect_file(&file)? {
                Inspection::Current(document_sha256) => {
                    report.valid += 1;
                    if let Some(digest) = entry_digest(&file.name) {
                        valid_digests.insert(digest, document_sha256);
                    }
                }
                Inspection::OtherEngine(document_sha256) => {
                    report.other_engine += 1;
                    if let Some(digest) = entry_digest(&file.name) {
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
                Inspection::Skipped => continue,
            }
            report.checked += 1;
        }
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
        for file in scan(&self.entries)? {
            if is_legacy_entry_name(&file.name) {
                if let Some(record) = self.quarantine_legacy_file(&file)? {
                    quarantined.push(record);
                }
                continue;
            }
            if !is_entry_name(&file.name) {
                continue;
            }
            match self.inspect_file(&file)? {
                Inspection::Current(_) | Inspection::Skipped => {}
                Inspection::OtherEngine(_) => {
                    if remove_if_present(&file.path)? {
                        removed_other_engine_entries += 1;
                    }
                    if let Some(digest) = entry_digest(&file.name) {
                        self.remove_sidecars(&digest)?;
                    }
                }
                Inspection::Quarantined(record) => {
                    self.remove_sidecars(&record.key_sha256)?;
                    quarantined.push(record);
                }
            }
        }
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
        let removed_entries = remove_files(&self.entries)?;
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
        let search_bytes = if search_path.exists() {
            None
        } else {
            Some(SearchSidecarIndex::build(document)?.to_bytes()?)
        };
        let spatial_bytes = if spatial_path.exists() {
            None
        } else {
            Some(SpatialSidecarIndex::build(document)?.to_bytes()?)
        };
        let _lock = self.lock_manifest()?;
        if let Some(search_bytes) = &search_bytes {
            let _ = self.publish_staged_locked(STAGING_SEARCH_FILE, &search_path, search_bytes)?;
        }
        if let Some(spatial_bytes) = &spatial_bytes {
            let _ =
                self.publish_staged_locked(STAGING_SPATIAL_FILE, &spatial_path, spatial_bytes)?;
        }
        let outcome = self.publish_staged_locked(STAGING_ENTRY_FILE, &entry_path, bytes)?;
        let mut manifest = self.load_manifest_locked()?;
        let (existed, changed) = manifest.touch(digest_bytes);
        let mut dirty = changed;
        if !existed {
            manifest.upsert(digest_bytes, bytes.len() as u64);
            dirty = true;
        }
        let evicted = self.apply_evictions(&mut manifest)?;
        if dirty || evicted > 0 {
            self.save_manifest_locked(&manifest)?;
        }
        drop(_lock);
        self.remove_stale_temporary_files(false)?;
        Ok(outcome)
    }

    fn load_sidecar<T>(
        &self,
        path: &Path,
        digest: &str,
        label: &str,
        decode: impl Fn(&[u8]) -> Result<T, DocsightError>,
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
        if metadata.len() > MAX_SIDECAR_BYTES {
            let record =
                self.quarantine_sidecar(path, digest, label, QuarantineReason::Oversized)?;
            return Ok(SidecarLookup::Quarantined(record));
        }
        let Some(bytes) = read_bounded(path, MAX_SIDECAR_BYTES)? else {
            return Ok(SidecarLookup::Miss);
        };
        match decode(&bytes) {
            Ok(index) => Ok(SidecarLookup::Hit(index)),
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
        valid_entries: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), DocsightError> {
        for file in scan(&self.indexes)? {
            if let Some(digest) = file
                .name
                .strip_suffix(&format!(".{SEARCH_SIDECAR_EXTENSION}"))
            {
                if !is_sha256(digest) {
                    continue;
                }
                let Some(expected_doc) = valid_entries.get(digest) else {
                    remove_if_present(&file.path)?;
                    continue;
                };
                if !file.regular {
                    self.quarantine_sidecar(
                        &file.path,
                        digest,
                        "search",
                        QuarantineReason::NotRegularFile,
                    )?;
                    continue;
                }
                let Some(bytes) = read_bounded(&file.path, MAX_SIDECAR_BYTES)? else {
                    continue;
                };
                let valid = SearchSidecarIndex::from_bytes(&bytes)
                    .and_then(|index| index.verify_document_sha256(expected_doc))
                    .is_ok();
                if !valid {
                    self.quarantine_sidecar(
                        &file.path,
                        digest,
                        "search",
                        QuarantineReason::Entry(EntryRejection::InvalidPayload),
                    )?;
                }
            } else if let Some(digest) = file
                .name
                .strip_suffix(&format!(".{SPATIAL_SIDECAR_EXTENSION}"))
            {
                if !is_sha256(digest) {
                    continue;
                }
                let Some(expected_doc) = valid_entries.get(digest) else {
                    remove_if_present(&file.path)?;
                    continue;
                };
                if !file.regular {
                    self.quarantine_sidecar(
                        &file.path,
                        digest,
                        "spatial",
                        QuarantineReason::NotRegularFile,
                    )?;
                    continue;
                }
                let Some(bytes) = read_bounded(&file.path, MAX_SIDECAR_BYTES)? else {
                    continue;
                };
                let valid = SpatialSidecarIndex::from_bytes(&bytes)
                    .and_then(|index| index.verify_document_sha256(expected_doc))
                    .is_ok();
                if !valid {
                    self.quarantine_sidecar(
                        &file.path,
                        digest,
                        "spatial",
                        QuarantineReason::Entry(EntryRejection::InvalidPayload),
                    )?;
                }
            }
        }
        Ok(())
    }

    fn lookup<T>(
        &self,
        key: &CacheKey,
        accept: &dyn Fn(&[u8]) -> Result<T, EntryRejection>,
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
            } else if metadata.len() > self.max_bytes {
                self.quarantine_file(&path, &digest, Evidence::Oversized)?
            } else {
                let Some(bytes) = read_bounded(&path, self.max_bytes)? else {
                    return Ok(Found::Miss);
                };
                match accept(&bytes) {
                    Ok(value) => {
                        self.record_access(digest_bytes, bytes.len() as u64)?;
                        return Ok(Found::Hit(value));
                    }
                    Err(rejection) => {
                        self.quarantine_file(&path, &digest, Evidence::Bytes(&bytes, rejection))?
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
            } else if metadata.len() > self.max_bytes {
                self.quarantine_file(&path, &digest, Evidence::Oversized)?
            } else {
                let Some(bytes) = read_bounded(&path, self.max_bytes)? else {
                    return Ok(Found::Miss);
                };
                match verify_entry(&bytes, key) {
                    Ok(_) => {
                        self.record_access(digest_bytes, bytes.len() as u64)?;
                        return Ok(Found::Hit(bytes));
                    }
                    Err(rejection) => {
                        self.quarantine_file(&path, &digest, Evidence::Bytes(&bytes, rejection))?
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
        file: &ScannedFile,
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

    fn entry_path(&self, digest: &str) -> PathBuf {
        self.entries.join(format!("{digest}.{ENTRY_EXTENSION}"))
    }

    fn search_sidecar_path(&self, digest: &str) -> PathBuf {
        self.indexes
            .join(format!("{digest}.{SEARCH_SIDECAR_EXTENSION}"))
    }

    fn spatial_sidecar_path(&self, digest: &str) -> PathBuf {
        self.indexes
            .join(format!("{digest}.{SPATIAL_SIDECAR_EXTENSION}"))
    }

    fn remove_sidecars(&self, digest: &str) -> Result<(), DocsightError> {
        remove_if_present(&self.search_sidecar_path(digest))?;
        remove_if_present(&self.spatial_sidecar_path(digest))?;
        Ok(())
    }

    fn inspect_file(&self, file: &ScannedFile) -> Result<Inspection, DocsightError> {
        let digest = entry_digest(&file.name).unwrap_or_else(|| file.name.clone());
        let outcome = if !file.regular {
            self.quarantine_file(&file.path, &digest, Evidence::NotRegularFile)?
        } else if file.bytes > self.max_bytes {
            self.quarantine_file(&file.path, &digest, Evidence::Oversized)?
        } else {
            let Some(bytes) = read_bounded(&file.path, self.max_bytes)? else {
                return Ok(Inspection::Skipped);
            };
            let rejection = match inspect_untrusted_entry(&bytes) {
                Ok((key, _)) if key.digest()? != digest => Evidence::Mismatched(&bytes),
                Ok((key, _)) if key.engine != self.engine => {
                    return Ok(Inspection::OtherEngine(key.document_sha256));
                }
                Ok((key, _)) => return Ok(Inspection::Current(key.document_sha256)),
                Err(error) => match (error.key, error.rejection) {
                    (Some(key), _) if key.digest()? != digest => Evidence::Mismatched(&bytes),
                    (Some(key), _) if key.engine != self.engine => {
                        return Ok(Inspection::OtherEngine(key.document_sha256));
                    }
                    (_, rejection) => Evidence::Bytes(&bytes, rejection),
                },
            };
            self.quarantine_file(&file.path, &digest, rejection)?
        };
        Ok(match outcome {
            Quarantine::Moved(record) => Inspection::Quarantined(record),
            Quarantine::Changed => Inspection::Skipped,
        })
    }

    fn quarantine_file(
        &self,
        path: &Path,
        digest: &str,
        evidence: Evidence<'_>,
    ) -> Result<Quarantine, DocsightError> {
        let (reason, unchanged) = match evidence {
            Evidence::NotRegularFile => (
                QuarantineReason::NotRegularFile,
                fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.file_type().is_file()),
            ),
            Evidence::Oversized => (
                QuarantineReason::Oversized,
                fs::symlink_metadata(path).is_ok_and(|metadata| {
                    metadata.file_type().is_file() && metadata.len() > self.max_bytes
                }),
            ),
            Evidence::Mismatched(bytes) => (
                QuarantineReason::FileNameMismatch,
                file_matches_bytes(path, bytes)?,
            ),
            Evidence::Bytes(bytes, rejection) => (
                QuarantineReason::Entry(rejection),
                file_matches_bytes(path, bytes)?,
            ),
        };
        if !unchanged {
            return Ok(Quarantine::Changed);
        }
        let target = self.quarantine.join(quarantine_name(digest, reason));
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
        let mut files = scan(&self.quarantine)?;
        if files.len() <= MAX_QUARANTINE_FILES {
            return Ok(());
        }
        sort_oldest_first(&mut files);
        let excess = files.len() - MAX_QUARANTINE_FILES;
        for file in files.into_iter().take(excess) {
            remove_if_present(&file.path)?;
        }
        Ok(())
    }

    fn publish_staged_locked(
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
        let outcome = match fs::hard_link(&staging_path, target) {
            Ok(()) => Ok(StoreOutcome::Stored),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Ok(StoreOutcome::AlreadyPresent)
            }
            Err(source) => Err(io_error(target, source)),
        };
        let cleanup = remove_if_present(&staging_path);
        match (outcome, cleanup) {
            (Ok(value), Ok(_)) => Ok(value),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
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
        for file in scan(&self.temporary)? {
            let stale = now
                .duration_since(file.modified)
                .is_ok_and(|age| age >= STALE_TEMPORARY_AGE);
            if (all || stale) && remove_if_present(&file.path)? {
                removed += 1;
            }
        }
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
            && metadata.len() <= MAX_MANIFEST_BYTES
            && let Some(bytes) = read_bounded(&self.manifest_path, MAX_MANIFEST_BYTES)?
            && bytes.len() as u64 <= MAX_MANIFEST_BYTES
            && let Some(manifest) = CacheManifest::decode(&bytes)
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
        let mut files: Vec<ScannedFile> = scan(&self.entries)?
            .into_iter()
            .filter(|file| is_entry_name(&file.name) && file.regular)
            .collect();
        sort_oldest_first(&mut files);
        let mut records = Vec::with_capacity(files.len());
        for file in files {
            if let Some(digest_hex) = entry_digest(&file.name)
                && let Some(digest_bytes) = decode_sha256(&digest_hex)
            {
                records.push((digest_bytes, file.bytes));
            }
        }
        Ok(CacheManifest::from_records(records))
    }

    fn save_manifest_locked(&self, manifest: &CacheManifest) -> Result<(), DocsightError> {
        let bytes = manifest.encode();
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
        let mut file = options
            .open(&staging_path)
            .map_err(|source| io_error(&staging_path, source))?;
        file.write_all(&bytes)
            .map_err(|source| io_error(&staging_path, source))?;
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
        if manifest.total_bytes() <= self.max_bytes
            && manifest.entry_count() as u64 <= self.max_entries
        {
            return Ok(0);
        }
        let mut evicted = 0_u64;
        for digest_bytes in manifest.drain_over_limit(self.max_bytes, self.max_entries) {
            let digest = hex(&digest_bytes);
            if remove_if_present(&self.entry_path(&digest))? {
                evicted += 1;
            }
            self.remove_sidecars(&digest)?;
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

fn file_matches_bytes(path: &Path, expected: &[u8]) -> Result<bool, DocsightError> {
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
    if !metadata.file_type().is_file() || metadata.len() != expected.len() as u64 {
        return Ok(false);
    }
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(DocsightError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let mut buffer = [0_u8; 8 * 1024];
    let mut remaining = expected;
    while !remaining.is_empty() {
        let to_read = remaining.len().min(COMPARE_CHUNK_BYTES.min(buffer.len()));
        let read = file
            .read(&mut buffer[..to_read])
            .map_err(|source| DocsightError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        if read == 0 || buffer[..read] != remaining[..read] {
            return Ok(false);
        }
        remaining = &remaining[read..];
    }
    let mut extra = [0_u8; 1];
    let trailing = file.read(&mut extra).map_err(|source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(trailing == 0)
}

fn read_bounded(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, DocsightError> {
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
    let metadata = file.metadata().map_err(|source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::new();
    if metadata.is_file()
        && metadata.len() > 0
        && metadata.len() <= max_bytes
        && let Ok(expected) = usize::try_from(metadata.len())
    {
        bytes
            .try_reserve_exact(expected)
            .map_err(|_| DocsightError::ResourceLimit {
                resource: "cache file bytes".to_owned(),
                limit: max_bytes,
            })?;
    }
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(Some(bytes))
}

fn probe_file(path: &Path) -> Option<(CacheKey, EntryProducer)> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(HEADER_PROBE_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    probe_header(&bytes)
}

fn scan(directory: &Path) -> Result<Vec<ScannedFile>, DocsightError> {
    let io_error = |source| DocsightError::Io {
        path: directory.to_path_buf(),
        source,
    };
    let mut files = Vec::new();
    for item in fs::read_dir(directory).map_err(io_error)? {
        let item = item.map_err(io_error)?;
        if files.len() >= MAX_SCANNED_FILES {
            return Err(DocsightError::ResourceLimit {
                resource: "cache directory files".to_owned(),
                limit: MAX_SCANNED_FILES as u64,
            });
        }
        let file_type = item.file_type().map_err(io_error)?;
        let metadata = match fs::symlink_metadata(item.path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => return Err(io_error(source)),
        };
        files.push(ScannedFile {
            path: item.path(),
            name: item.file_name().to_string_lossy().into_owned(),
            bytes: metadata.len(),
            modified: metadata.modified().map_err(io_error)?,
            regular: file_type.is_file(),
        });
    }
    files.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(files)
}

fn sort_oldest_first(files: &mut [ScannedFile]) {
    files.sort_by(|left, right| {
        left.modified
            .cmp(&right.modified)
            .then_with(|| left.name.cmp(&right.name))
    });
}

fn remove_files(directory: &Path) -> Result<u64, DocsightError> {
    let mut removed = 0;
    for file in scan(directory)? {
        if remove_if_present(&file.path)? {
            removed += 1;
        }
    }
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

fn is_entry_name(name: &str) -> bool {
    entry_digest(name).is_some()
}

fn entry_digest(name: &str) -> Option<String> {
    name.strip_suffix(&format!(".{ENTRY_EXTENSION}"))
        .filter(|stem| is_sha256(stem))
        .map(str::to_owned)
}

fn is_legacy_entry_name(name: &str) -> bool {
    name.strip_suffix(&format!(".{LEGACY_ENTRY_EXTENSION}"))
        .is_some_and(is_sha256)
}

fn quarantine_name(digest: &str, reason: QuarantineReason) -> String {
    format!("{digest}.{}.{ENTRY_EXTENSION}", reason.code())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(directory: &Path) -> Result<DocumentCache, DocsightError> {
        DocumentCache::open(
            &CacheConfig {
                directory: directory.to_path_buf(),
                max_bytes: 1024 * 1024,
                max_entries: 8,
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
        fs::write(&path, b"published by another process").map_err(io_error)?;

        let outcome = cache.quarantine_file(
            &path,
            &digest,
            Evidence::Bytes(
                b"the bytes that were rejected",
                EntryRejection::PayloadDigest,
            ),
        )?;
        assert!(matches!(outcome, Quarantine::Changed));
        assert_eq!(
            fs::read(&path).map_err(io_error)?,
            b"published by another process"
        );
        assert_eq!(scan(&cache.quarantine)?.len(), 0);

        let outcome = cache.quarantine_file(
            &path,
            &digest,
            Evidence::Bytes(
                b"published by another process",
                EntryRejection::PayloadDigest,
            ),
        )?;
        assert!(matches!(outcome, Quarantine::Moved(_)));
        assert!(!path.exists());
        assert_eq!(scan(&cache.quarantine)?.len(), 1);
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
                max_bytes: 64,
                max_entries: 4,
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
        };
        let oversized = vec![0xFF_u8; 128];
        assert_eq!(
            cache.accept_entry_bytes(&key, &oversized)?,
            Ok(StoreOutcome::ExceedsLimit)
        );
        assert_eq!(scan(&cache.quarantine)?.len(), 0);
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
}
