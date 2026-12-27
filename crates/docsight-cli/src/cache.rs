use crate::{emit_warnings, output_serialization_error, stdout_error};
use docsight_cache::{
    ArtifactBucket, ArtifactCacheKey, ArtifactLookup, CacheClearReport, CacheConfig, CacheKey,
    CachePruneReport, CacheStats, CacheVerifyReport, DocumentCache, EngineIdentity, EntryLookup,
    EntryProducer, Lookup, QuarantineRecord, SecretBytes, SidecarLookup, cached_executable_sha256,
    decode_entry_from_reader, encode_entry_to_file, validate_artifact_member_name,
};
use docsight_core::{
    DEFAULT_IO_WINDOW_BYTES, Diagnostic, DocsightError, Document, DocumentFormat, DocumentSource,
    Rect, ResourceBudget, SearchSidecarReader, SpatialSidecarReader,
};
use docsight_render::{
    RenderFormat, RenderOverlayOptions, RenderTarget,
    trace::{TraceDecisionCoverage, TraceTarget},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) const CACHE_HANDOFF_ENV: &str = "DOCSIGHT_CACHE_HANDOFF_DIR";
pub(crate) const ARTIFACT_CACHE_ENV: &str = "DOCSIGHT_SANDBOX_ARTIFACT_CACHE";
pub(crate) const CACHE_LAYOUT: &str = "docsight.cache/v1";
pub(crate) const CACHE_KEY_FILE_FLAG: &str = "--cache-key-file";
pub(crate) const CACHE_ARTIFACT_BUCKETS: &[&str] = &["raster", "crop", "trace", "bundle", "diff"];
pub(crate) const CACHE_ENCRYPTION: &str = "chacha20-poly1305-pbkdf2-hmac-sha256";
pub(crate) const LAYOUT_PROFILE: &str = "semantic-ir-v1/docx-normalized-v1";
pub(crate) const CACHE_FLAGS: &[&str] = &[
    "--cache-dir",
    "--cache-max-bytes",
    "--cache-max-entries",
    CACHE_KEY_FILE_FLAG,
];
pub(crate) const CACHE_KEY_COMPONENTS: &[&str] = &[
    "document_sha256",
    "document_format",
    "executable_sha256",
    "engine_version",
    "ir_schema_version",
    "layout_profile",
    "layout_font_fingerprint",
];
pub(crate) const CACHE_MAINTENANCE_ACTIONS: &[&str] = &["stats", "verify", "prune", "clear"];
pub(crate) const CACHED_COMMANDS: &[&str] = &[
    "inspect", "outline", "text", "tables", "table", "page", "images", "links", "evidence",
    "coverage", "hit", "query", "find", "overview", "focus", "peek", "context", "resolve",
    "render", "crop", "bundle", "diff",
];

const HANDOFF_KEY_FILE: &str = "key.json";
const HANDOFF_ENTRY_FILE: &str = "entry.dscz";
const HANDOFF_RESULT_FILE: &str = "result.dscz";
const HANDOFF_REJECTED_FILE: &str = "rejected";
const HANDOFF_PARTIAL_FILE: &str = "result.partial";
const STAGED_CACHE_META_FILE: &str = "cache-meta.json";
const STAGED_MANIFEST_FILE: &str = "manifest.ndjson";
const MAX_HANDOFF_KEY_BYTES: u64 = 64 * 1024;
const STREAM_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct CacheSettings {
    pub(crate) directory: PathBuf,
    pub(crate) max_bytes: Option<u64>,
    pub(crate) max_entries: Option<u64>,
    pub(crate) key_file: Option<PathBuf>,
}

impl CacheSettings {
    pub(crate) fn new(
        directory: &Path,
        max_bytes: Option<usize>,
        max_entries: Option<u64>,
        key_file: Option<&Path>,
    ) -> Self {
        Self {
            directory: directory.to_path_buf(),
            max_bytes: max_bytes.map(|bytes| bytes as u64),
            max_entries,
            key_file: key_file.map(Path::to_path_buf),
        }
    }

    fn config(&self) -> Result<CacheConfig, DocsightError> {
        let encryption_key = self
            .key_file
            .as_deref()
            .map(read_cache_key_file)
            .transpose()?;
        Ok(CacheConfig {
            directory: self.directory.clone(),
            max_bytes: self.max_bytes,
            max_entries: self.max_entries,
            encryption_key,
        })
    }

    pub(crate) fn open(&self, executable: &Path) -> Result<DocumentCache, DocsightError> {
        DocumentCache::open_with_pressure_probe(
            &self.config()?,
            engine_identity(executable)?,
            Arc::new(docsight_worker::OsPressureProbe::new()),
        )
    }
}

struct ZeroizeVec(Vec<u8>);

impl Drop for ZeroizeVec {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

fn read_cache_key_file(path: &Path) -> Result<SecretBytes, DocsightError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !metadata.file_type().is_file() {
        return Err(DocsightError::InvalidArgument {
            message: "cache key path must identify a regular file".to_owned(),
        });
    }
    let mut file = File::open(path).map_err(|source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut buffer = ZeroizeVec(Vec::new());
    file.read_to_end(&mut buffer.0)
        .map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if buffer.0.last() == Some(&b'\n') {
        buffer.0.pop();
        if buffer.0.last() == Some(&b'\r') {
            buffer.0.pop();
        }
    }
    if buffer.0.is_empty() {
        return Err(DocsightError::InvalidArgument {
            message: "cache key file must contain a non-empty passphrase".to_owned(),
        });
    }
    if buffer.0.contains(&b'\n') || buffer.0.contains(&b'\r') {
        return Err(DocsightError::InvalidArgument {
            message: "cache key file must contain exactly one line".to_owned(),
        });
    }
    Ok(SecretBytes::new(std::mem::take(&mut buffer.0)))
}

#[derive(Clone, Copy)]
pub(crate) struct Reporting {
    pub(crate) quiet: bool,
    pub(crate) json_errors: bool,
}

pub(crate) struct DocumentLoader<'a> {
    password: &'a [u8],
    cache: Option<LoaderCache>,
    reporting: Reporting,
    max_document_bytes: Option<u64>,
    budget: ResourceBudget,
}

enum LoaderCache {
    Store(Box<DocumentCache>),
    Handoff(Box<HandoffChild>),
}

impl<'a> DocumentLoader<'a> {
    pub(crate) fn for_invocation(
        password: &'a [u8],
        settings: Option<&CacheSettings>,
        reporting: Reporting,
        max_document_bytes: Option<u64>,
    ) -> Result<Self, DocsightError> {
        let handoff = std::env::var_os(CACHE_HANDOFF_ENV);
        let cache = match (handoff, settings) {
            (Some(_), Some(_)) => {
                return Err(DocsightError::InvalidArgument {
                    message: "sandbox workers receive the cache from their parent and cannot open --cache-dir"
                        .to_owned(),
                });
            }
            (Some(directory), None) => Some(LoaderCache::Handoff(Box::new(HandoffChild::open(
                PathBuf::from(directory),
            )?))),
            (None, Some(settings)) => Some(LoaderCache::Store(Box::new(
                settings.open(&running_executable()?)?,
            ))),
            (None, None) => None,
        };
        Ok(Self {
            password,
            cache,
            reporting,
            max_document_bytes,
            budget: ResourceBudget {
                max_document_bytes,
                ..ResourceBudget::default()
            },
        })
    }

    pub(crate) fn with_budget(mut self, budget: ResourceBudget) -> Self {
        self.max_document_bytes = budget.max_document_bytes;
        self.budget = budget;
        self
    }

    pub(crate) fn budget(&self) -> &ResourceBudget {
        &self.budget
    }

    pub(crate) fn open_source(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<DocumentSource, DocsightError> {
        DocumentSource::open_with_optional_limit(path, self.max_document_bytes)
    }

    pub(crate) fn password(&self) -> &'a [u8] {
        self.password
    }

    pub(crate) fn load(&self, source: &DocumentSource) -> Result<Document, DocsightError> {
        let document = self.load_with(source, || {
            docsight_ingest::ingest_semantic_with_media_policy_and_budget(
                source,
                self.password,
                docsight_ingest::MediaPolicy::HashAndLoad,
                &self.budget,
            )
        })?;
        match source.format() {
            DocumentFormat::Docx => Ok(std::sync::Arc::unwrap_or_clone(
                docsight_layout::layout_docx_with_budget(document, &self.budget)?.document,
            )),
            DocumentFormat::Pdf => Ok(document),
        }
    }

    pub(crate) fn load_with_search_reader(
        &self,
        source: &DocumentSource,
    ) -> Result<(Document, Option<SearchSidecarReader>), DocsightError> {
        let document = self.load(source)?;
        let reader = if source.format() == DocumentFormat::Pdf {
            self.load_search_sidecar_reader(source)?
        } else {
            None
        };
        Ok((document, reader))
    }

    pub(crate) fn load_with_spatial_reader(
        &self,
        source: &DocumentSource,
    ) -> Result<(Document, Option<SpatialSidecarReader>), DocsightError> {
        let document = self.load(source)?;
        let reader = if source.format() == DocumentFormat::Pdf {
            self.load_spatial_sidecar_reader(source)?
        } else {
            None
        };
        Ok((document, reader))
    }

    fn load_search_sidecar_reader(
        &self,
        source: &DocumentSource,
    ) -> Result<Option<SearchSidecarReader>, DocsightError> {
        let Some(LoaderCache::Store(cache)) = &self.cache else {
            return Ok(None);
        };
        let key = cache.key_for_with_password(source, self.password);
        match cache.get_search_reader(&key)? {
            SidecarLookup::Hit(reader) => Ok(Some(reader)),
            SidecarLookup::Miss => Ok(None),
            SidecarLookup::Quarantined(record) => {
                warn_sidecar_quarantined(&record, "search", self.reporting)?;
                Ok(None)
            }
        }
    }

    fn load_spatial_sidecar_reader(
        &self,
        source: &DocumentSource,
    ) -> Result<Option<SpatialSidecarReader>, DocsightError> {
        let Some(LoaderCache::Store(cache)) = &self.cache else {
            return Ok(None);
        };
        let key = cache.key_for_with_password(source, self.password);
        match cache.get_spatial_reader(&key)? {
            SidecarLookup::Hit(reader) => Ok(Some(reader)),
            SidecarLookup::Miss => Ok(None),
            SidecarLookup::Quarantined(record) => {
                warn_sidecar_quarantined(&record, "spatial", self.reporting)?;
                Ok(None)
            }
        }
    }

    pub(crate) fn load_semantic(&self, source: &DocumentSource) -> Result<Document, DocsightError> {
        let media_policy = if self.cache.is_some() {
            docsight_ingest::MediaPolicy::HashAndLoad
        } else {
            docsight_ingest::MediaPolicy::Skip
        };
        self.load_with(source, || {
            docsight_ingest::ingest_semantic_with_media_policy_and_budget(
                source,
                self.password,
                media_policy,
                &self.budget,
            )
        })
    }

    pub(crate) fn load_with(
        &self,
        source: &DocumentSource,
        ingest: impl FnOnce() -> Result<Document, DocsightError>,
    ) -> Result<Document, DocsightError> {
        match &self.cache {
            None => ingest(),
            Some(LoaderCache::Store(cache)) => {
                let key = cache.key_for_with_password(source, self.password);
                match cache.get(&key)? {
                    Lookup::Hit(document) => return Ok(*document),
                    Lookup::Miss => {}
                    Lookup::Quarantined(record) => warn_quarantined(&record, self.reporting)?,
                }
                let document = ingest()?;
                cache.put(&key, &document, EntryProducer::InProcess)?;
                Ok(document)
            }
            Some(LoaderCache::Handoff(handoff)) => handoff.load(source, ingest),
        }
    }
}

pub(crate) fn request_scoped_loader<'a>(
    password: &'a [u8],
    reporting: Reporting,
    max_document_bytes: Option<u64>,
) -> DocumentLoader<'a> {
    DocumentLoader {
        password,
        cache: None,
        reporting,
        max_document_bytes,
        budget: ResourceBudget {
            max_document_bytes,
            ..ResourceBudget::default()
        },
    }
}

struct HandoffChild {
    directory: PathBuf,
    key: CacheKey,
}

impl HandoffChild {
    fn open(directory: PathBuf) -> Result<Self, DocsightError> {
        let path = directory.join(HANDOFF_KEY_FILE);
        let bytes = read_bounded(&path, MAX_HANDOFF_KEY_BYTES)?.ok_or_else(|| {
            handoff_failure(format!("cache handoff key {} is missing", path.display()))
        })?;
        let key: CacheKey = serde_json::from_slice(&bytes)
            .map_err(|error| handoff_failure(format!("cache handoff key is invalid: {error}")))?;
        if !key.is_well_formed() {
            return Err(handoff_failure("cache handoff key is malformed"));
        }
        Ok(Self { directory, key })
    }

    fn load(
        &self,
        source: &DocumentSource,
        ingest: impl FnOnce() -> Result<Document, DocsightError>,
    ) -> Result<Document, DocsightError> {
        if source.sha256() != self.key.document_sha256
            || source.format() != self.key.document_format
        {
            return ingest();
        }
        let entry = self.directory.join(HANDOFF_ENTRY_FILE);
        match File::open(&entry) {
            Ok(file) => {
                let reader = BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, file);
                match decode_entry_from_reader(reader, &self.key) {
                    Ok(document) => return Ok(document),
                    Err(_) => write_new(&self.directory.join(HANDOFF_REJECTED_FILE), &[])?,
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(DocsightError::Io {
                    path: entry,
                    source,
                });
            }
        }
        let document = ingest()?;
        self.write_result(&document)?;
        Ok(document)
    }

    fn write_result(&self, document: &Document) -> Result<(), DocsightError> {
        let partial = self.directory.join(HANDOFF_PARTIAL_FILE);
        let target = self.directory.join(HANDOFF_RESULT_FILE);
        let _ = encode_entry_to_file(
            &self.key,
            document,
            EntryProducer::SandboxWorker,
            &self.directory,
            &partial,
        )?;
        std::fs::rename(&partial, &target).map_err(|source| DocsightError::Io {
            path: target,
            source,
        })
    }
}

pub(crate) struct SandboxCacheHandoff {
    cache: DocumentCache,
    key: CacheKey,
    handoff_key: CacheKey,
    executable: PathBuf,
    directory: tempfile::TempDir,
    hit: bool,
}

impl SandboxCacheHandoff {
    pub(crate) fn prepare(
        settings: &CacheSettings,
        document: &Path,
        executable: &Path,
        password: &[u8],
        reporting: Reporting,
        max_document_bytes: Option<u64>,
    ) -> Result<Option<Self>, DocsightError> {
        let source = DocumentSource::open_with_optional_limit(document, max_document_bytes)?;
        let cache = settings.open(executable)?;
        let key = cache.key_for_with_password(&source, password);
        let handoff_key = if cache.is_encrypted() {
            key.without_password_binding()
        } else {
            key.clone()
        };
        let directory = tempfile::Builder::new()
            .prefix("docsight-cache-handoff-")
            .tempdir()
            .map_err(|source| DocsightError::Io {
                path: PathBuf::from("<cache-handoff>"),
                source,
            })?;
        let key_bytes = serde_json::to_vec(&handoff_key).map_err(output_serialization_error)?;
        write_new(&directory.path().join(HANDOFF_KEY_FILE), &key_bytes)?;
        let hit = if cache.is_encrypted() {
            match cache.get(&key)? {
                Lookup::Hit(document) => {
                    let _ = encode_entry_to_file(
                        &handoff_key,
                        &document,
                        EntryProducer::SandboxWorker,
                        directory.path(),
                        &directory.path().join(HANDOFF_ENTRY_FILE),
                    )?;
                    true
                }
                Lookup::Miss => false,
                Lookup::Quarantined(record) => {
                    warn_quarantined(&record, reporting)?;
                    false
                }
            }
        } else {
            match cache.copy_entry_to_file(&key, &directory.path().join(HANDOFF_ENTRY_FILE))? {
                EntryLookup::Hit(_) => true,
                EntryLookup::Miss => false,
                EntryLookup::Quarantined(record) => {
                    warn_quarantined(&record, reporting)?;
                    false
                }
            }
        };
        Ok(Some(Self {
            cache,
            key,
            handoff_key,
            executable: executable.to_path_buf(),
            directory,
            hit,
        }))
    }

    pub(crate) fn environment(&self) -> Result<Vec<(String, String)>, DocsightError> {
        let directory = self.directory.path();
        let mut read_paths = vec![path_text(&directory.join(HANDOFF_KEY_FILE))?];
        if self.hit {
            read_paths.push(path_text(&directory.join(HANDOFF_ENTRY_FILE))?);
        }
        let write_paths = vec![path_text(directory)?];
        Ok(vec![
            (CACHE_HANDOFF_ENV.to_owned(), path_text(directory)?),
            (
                docsight_worker::SANDBOX_READ_PATHS_ENV.to_owned(),
                serde_json::to_string(&read_paths).map_err(output_serialization_error)?,
            ),
            (
                docsight_worker::SANDBOX_WRITE_PATHS_ENV.to_owned(),
                serde_json::to_string(&write_paths).map_err(output_serialization_error)?,
            ),
        ])
    }

    pub(crate) fn commit(self, reporting: Reporting) -> Result<(), DocsightError> {
        if self.hit {
            if !self.directory.path().join(HANDOFF_REJECTED_FILE).exists() {
                return Ok(());
            }
            if let Some(record) = self.cache.revalidate(&self.key)? {
                warn_quarantined(&record, reporting)?;
            }
        }
        let result = self.directory.path().join(HANDOFF_RESULT_FILE);
        if !result.exists() {
            return Ok(());
        }
        if let Some(limit) = self.cache.max_bytes()
            && std::fs::symlink_metadata(&result)
                .map_err(|source| DocsightError::Io {
                    path: result.clone(),
                    source,
                })?
                .len()
                > limit
        {
            return Ok(());
        }
        if engine_identity(&self.executable)? != *self.cache.engine() {
            return emit_warnings(
                &[Diagnostic::warning(
                    "CACHE_RESULT_DISCARDED",
                    format!(
                        "the sandbox worker executable {} changed while the document was parsed",
                        self.executable.display()
                    ),
                    "the parsed document IR was not stored in the cache",
                )],
                reporting.quiet,
                reporting.json_errors,
            );
        }
        if self.cache.is_encrypted() {
            let file = File::open(&result).map_err(|source| DocsightError::Io {
                path: result.clone(),
                source,
            })?;
            let reader = BufReader::with_capacity(DEFAULT_IO_WINDOW_BYTES, file);
            let document =
                decode_entry_from_reader(reader, &self.handoff_key).map_err(|error| {
                    DocsightError::VerificationFailed {
                        message: format!(
                            "sandbox cache handoff result failed validation: {error:?}"
                        ),
                    }
                })?;
            let _ = self
                .cache
                .put(&self.key, &document, EntryProducer::SandboxWorker)?;
            return Ok(());
        }
        match self.cache.accept_entry_file(&self.key, &result)? {
            Ok(_) => Ok(()),
            Err(record) => warn_quarantined(&record, reporting),
        }
    }
}

pub(crate) fn strip_cache_arguments(arguments: Vec<String>) -> Vec<String> {
    let mut stripped = Vec::with_capacity(arguments.len());
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            stripped.push(argument);
            stripped.extend(arguments);
            break;
        }
        if CACHE_FLAGS.contains(&argument.as_str()) {
            arguments.next();
            continue;
        }
        let inline = CACHE_FLAGS.iter().any(|flag| {
            argument
                .strip_prefix(flag)
                .is_some_and(|rest| rest.starts_with('='))
        });
        if !inline {
            stripped.push(argument);
        }
    }
    stripped
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CacheAction {
    Stats,
    Verify,
    Prune,
    Clear,
}

impl CacheAction {
    fn name(self) -> &'static str {
        match self {
            Self::Stats => "stats",
            Self::Verify => "verify",
            Self::Prune => "prune",
            Self::Clear => "clear",
        }
    }
}

#[derive(Serialize)]
struct CacheCommandResult {
    action: &'static str,
    layout: &'static str,
    engine: EngineIdentity,
    #[serde(skip_serializing_if = "Option::is_none")]
    verify: Option<CacheVerifyReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prune: Option<CachePruneReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    clear: Option<CacheClearReport>,
    stats: CacheStats,
}

#[derive(Serialize)]
struct CacheEnvelope<'a> {
    schema: &'static str,
    engine: &'static str,
    result: &'a CacheCommandResult,
}

pub(crate) fn cache_command(
    settings: &CacheSettings,
    action: CacheAction,
    json: bool,
    ndjson: bool,
    reporting: Reporting,
) -> Result<(), DocsightError> {
    let cache = settings.open(&running_executable()?)?;
    let mut result = CacheCommandResult {
        action: action.name(),
        layout: CACHE_LAYOUT,
        engine: cache.engine().clone(),
        verify: None,
        prune: None,
        clear: None,
        stats: cache.stats()?,
    };
    let quarantined = match action {
        CacheAction::Stats => Vec::new(),
        CacheAction::Verify => {
            let report = cache.verify()?;
            let records = report.quarantined.clone();
            result.verify = Some(report);
            records
        }
        CacheAction::Prune => {
            let report = cache.prune()?;
            let records = report.quarantined.clone();
            result.prune = Some(report);
            records
        }
        CacheAction::Clear => {
            result.clear = Some(cache.clear()?);
            Vec::new()
        }
    };
    if action != CacheAction::Stats {
        result.stats = cache.stats()?;
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    if ndjson {
        let meta = serde_json::json!({
            "seq": 1,
            "type": "meta",
            "schema": docsight_agent::AGENT_SCHEMA,
            "engine": env!("CARGO_PKG_VERSION"),
            "scope": "cache",
        });
        let mut item = serde_json::to_value(&result).map_err(output_serialization_error)?;
        if let Some(fields) = item.as_object_mut() {
            fields.insert("seq".to_owned(), serde_json::json!(2));
            fields.insert("type".to_owned(), serde_json::json!("cache"));
        }
        let done = serde_json::json!({
            "seq": 3,
            "type": "done",
            "limits": {
                "truncated": false,
                "total_items": 1,
                "returned_items": 1,
            },
        });
        for value in [meta, item, done] {
            serde_json::to_writer(&mut writer, &value).map_err(output_serialization_error)?;
            writer.write_all(b"\n").map_err(stdout_error)?;
        }
        return Ok(());
    }
    if json {
        let envelope = CacheEnvelope {
            schema: docsight_agent::AGENT_SCHEMA,
            engine: env!("CARGO_PKG_VERSION"),
            result: &result,
        };
        serde_json::to_writer(&mut writer, &envelope).map_err(output_serialization_error)?;
        return writer.write_all(b"\n").map_err(stdout_error);
    }

    let stats = &result.stats;
    let mut rows = vec![("action", result.action.to_owned())];
    if let Some(report) = &result.verify {
        rows.push(("checked", report.checked.to_string()));
        rows.push(("valid", report.valid.to_string()));
        rows.push(("other_engine", report.other_engine.to_string()));
        rows.push(("quarantined", report.quarantined.len().to_string()));
    }
    if let Some(report) = &result.prune {
        rows.push((
            "removed_quarantined_files",
            report.removed_quarantined_files.to_string(),
        ));
        rows.push((
            "removed_temporary_files",
            report.removed_temporary_files.to_string(),
        ));
        rows.push((
            "removed_other_engine",
            report.removed_other_engine_entries.to_string(),
        ));
        rows.push(("quarantined", report.quarantined.len().to_string()));
        rows.push(("evicted_entries", report.evicted_entries.to_string()));
    }
    if let Some(report) = &result.clear {
        rows.push(("removed_entries", report.removed_entries.to_string()));
        rows.push((
            "removed_quarantined_files",
            report.removed_quarantined_files.to_string(),
        ));
        rows.push((
            "removed_temporary_files",
            report.removed_temporary_files.to_string(),
        ));
    }
    rows.extend([
        ("encrypted", stats.encrypted.to_string()),
        ("entries", stats.entries.to_string()),
        ("entry_bytes", stats.entry_bytes.to_string()),
        ("artifact_entries", stats.artifact_entries.to_string()),
        ("artifact_bytes", stats.artifact_bytes.to_string()),
        (
            "current_engine_entries",
            stats.current_engine_entries.to_string(),
        ),
        (
            "other_engine_entries",
            stats.other_engine_entries.to_string(),
        ),
        ("unreadable_entries", stats.unreadable_entries.to_string()),
        ("in_process_entries", stats.in_process_entries.to_string()),
        (
            "sandbox_worker_entries",
            stats.sandbox_worker_entries.to_string(),
        ),
        ("quarantined_files", stats.quarantined_files.to_string()),
        ("quarantined_bytes", stats.quarantined_bytes.to_string()),
        ("temporary_files", stats.temporary_files.to_string()),
        (
            "max_bytes",
            stats
                .max_bytes
                .map_or_else(|| "pressure".to_owned(), |v| v.to_string()),
        ),
        (
            "max_entries",
            stats
                .max_entries
                .map_or_else(|| "pressure".to_owned(), |v| v.to_string()),
        ),
    ]);
    for (label, value) in rows {
        writeln!(writer, "{label:<26} {value}").map_err(stdout_error)?;
    }
    drop(writer);
    for record in &quarantined {
        warn_quarantined(record, reporting)?;
    }
    Ok(())
}

fn warn_quarantined(record: &QuarantineRecord, reporting: Reporting) -> Result<(), DocsightError> {
    emit_warnings(
        &[Diagnostic::warning(
            "CACHE_ENTRY_QUARANTINED",
            format!(
                "cache entry {} failed validation ({}) and was moved to quarantine",
                record.key_sha256,
                record.reason.code()
            ),
            "the entry was not used; the document IR is produced by parsing the document again",
        )],
        reporting.quiet,
        reporting.json_errors,
    )
}

fn warn_sidecar_quarantined(
    record: &QuarantineRecord,
    label: &str,
    reporting: Reporting,
) -> Result<(), DocsightError> {
    emit_warnings(
        &[Diagnostic::warning(
            "CACHE_SIDECAR_QUARANTINED",
            format!(
                "cache {label} sidecar index {} failed validation ({}) and was moved to quarantine",
                record.key_sha256,
                record.reason.code()
            ),
            "the sidecar index was not used; the query ran directly over the document IR",
        )],
        reporting.quiet,
        reporting.json_errors,
    )
}

pub(crate) fn engine_identity(executable: &Path) -> Result<EngineIdentity, DocsightError> {
    EngineIdentity::for_cached_executable(
        executable,
        LAYOUT_PROFILE,
        &docsight_layout::font_fingerprint()?,
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CachedRenderMetadata {
    pub(crate) page: u32,
    pub(crate) dpi: u16,
    pub(crate) bbox: Rect,
    pub(crate) width_px: u32,
    pub(crate) height_px: u32,
    pub(crate) media_type: String,
    pub(crate) output_sha256: String,
    pub(crate) output_bytes: u64,
    pub(crate) warnings: Vec<Diagnostic>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CachedTraceMetadata {
    pub(crate) output_sha256: String,
    pub(crate) output_bytes: u64,
    pub(crate) trace_schema: String,
    pub(crate) target: TraceTarget,
    pub(crate) display_list_sha256: String,
    pub(crate) raster_sha256: String,
    pub(crate) decision_coverage: TraceDecisionCoverage,
    pub(crate) resource_count: usize,
    pub(crate) glyph_run_count: usize,
    pub(crate) table_sizing_decision_count: usize,
    pub(crate) pagination_decision_count: usize,
    pub(crate) display_operation_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CachedBundleMetadata {
    pub(crate) output_sha256: String,
    pub(crate) output_bytes: u64,
    pub(crate) target: TraceTarget,
    pub(crate) evidence_count: usize,
    pub(crate) crop_included: bool,
    pub(crate) trace_display_list_sha256: String,
    pub(crate) trace_raster_sha256: String,
    pub(crate) warnings: Vec<Diagnostic>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub(crate) enum StagedCacheMeta {
    Render {
        raster: CachedRenderMetadata,
        trace: Option<CachedTraceMetadata>,
    },
    Crop {
        raster: CachedRenderMetadata,
    },
    Bundle {
        bundle: CachedBundleMetadata,
    },
    Diff {
        result: Box<docsight_diff::DocumentDiffResult>,
    },
}

pub(crate) fn canonical_f32_bits(value: f32) -> u32 {
    if value == 0.0 {
        0.0_f32.to_bits()
    } else {
        value.to_bits()
    }
}

pub(crate) fn canonical_render_target(target: &RenderTarget) -> serde_json::Value {
    match target {
        RenderTarget::Page { page } => serde_json::json!({
            "kind": "page",
            "page": page,
        }),
        RenderTarget::Region { page, bbox } => serde_json::json!({
            "kind": "region",
            "page": page,
            "x0": canonical_f32_bits(bbox.x0),
            "y0": canonical_f32_bits(bbox.y0),
            "x1": canonical_f32_bits(bbox.x1),
            "y1": canonical_f32_bits(bbox.y1),
        }),
        RenderTarget::Object { id } => serde_json::json!({
            "kind": "object",
            "id": id,
        }),
    }
}

fn sha256_json_hex(value: &serde_json::Value) -> Result<String, DocsightError> {
    let encoded = serde_json::to_vec(value).map_err(output_serialization_error)?;
    Ok(Sha256::digest(encoded)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub(crate) fn render_options_sha256(
    target: &RenderTarget,
    dpi: u16,
    format: RenderFormat,
    overlay: RenderOverlayOptions,
    budget: &ResourceBudget,
) -> Result<String, DocsightError> {
    let format_name = match format {
        RenderFormat::Png => "png",
        RenderFormat::Svg => "svg",
    };
    sha256_json_hex(&serde_json::json!({
        "kind": "raster",
        "target": canonical_render_target(target),
        "dpi": dpi,
        "format": format_name,
        "debug_boxes": overlay.debug_boxes,
        "labels": overlay.labels,
        "budget": budget,
    }))
}

pub(crate) fn crop_options_sha256(
    target: &RenderTarget,
    dpi: u16,
    budget: &ResourceBudget,
) -> Result<String, DocsightError> {
    sha256_json_hex(&serde_json::json!({
        "kind": "crop",
        "target": canonical_render_target(target),
        "dpi": dpi,
        "budget": budget,
    }))
}

pub(crate) fn trace_options_sha256(
    target: &RenderTarget,
    dpi: u16,
    budget: &ResourceBudget,
) -> Result<String, DocsightError> {
    sha256_json_hex(&serde_json::json!({
        "kind": "trace",
        "target": canonical_render_target(target),
        "dpi": dpi,
        "budget": budget,
    }))
}

pub(crate) fn bundle_options_sha256(
    target: &RenderTarget,
    dpi: u16,
    include_crop: bool,
    budget: &ResourceBudget,
) -> Result<String, DocsightError> {
    sha256_json_hex(&serde_json::json!({
        "kind": "bundle",
        "target": canonical_render_target(target),
        "dpi": dpi,
        "include_crop": include_crop,
        "budget": budget,
    }))
}

pub(crate) fn diff_options_sha256(
    options: &docsight_diff::DiffOptions,
    budget: &ResourceBudget,
) -> Result<String, DocsightError> {
    sha256_json_hex(&serde_json::json!({
        "kind": "diff",
        "visual": options.visual,
        "visual_heatmap": options.visual_heatmap,
        "emit_blink_gif": options.emit_blink_gif,
        "emit_visual_artifacts": options.emit_visual_artifacts,
        "dpi": options.dpi,
        "threshold": options.threshold,
        "budget": budget,
    }))
}

pub(crate) fn artifact_media_type(value: &str) -> Result<&'static str, DocsightError> {
    match value {
        "image/png" => Ok("image/png"),
        "image/svg+xml" => Ok("image/svg+xml"),
        other => Err(DocsightError::VerificationFailed {
            message: format!("cached render artifact has unsupported media type {other:?}"),
        }),
    }
}

pub(crate) fn warn_artifact_quarantined(
    record: &QuarantineRecord,
    bucket: ArtifactBucket,
    reporting: Reporting,
) -> Result<(), DocsightError> {
    emit_warnings(
        &[Diagnostic::warning(
            "CACHE_ENTRY_QUARANTINED",
            format!(
                "cached {} artifact {} failed validation ({}) and was moved to quarantine",
                bucket.dir_name(),
                record.key_sha256,
                record.reason.code()
            ),
            "the cached artifact was not used; it was recomputed from the document",
        )],
        reporting.quiet,
        reporting.json_errors,
    )
}

pub(crate) type LoadedArtifact<M> = (M, Vec<(String, PathBuf)>);

pub(crate) fn load_artifact_hit<M: for<'de> Deserialize<'de>>(
    cache: &DocumentCache,
    key: &ArtifactCacheKey,
    extract_dir: &Path,
    reporting: Reporting,
) -> Result<Option<LoadedArtifact<M>>, DocsightError> {
    match cache.get_artifact(key, extract_dir)? {
        ArtifactLookup::Hit(hit) => {
            let metadata: M = serde_json::from_slice(&hit.metadata).map_err(|error| {
                DocsightError::VerificationFailed {
                    message: format!("cached artifact metadata is invalid: {error}"),
                }
            })?;
            Ok(Some((metadata, hit.files)))
        }
        ArtifactLookup::Miss => Ok(None),
        ArtifactLookup::Quarantined(record) => {
            warn_artifact_quarantined(&record, key.bucket, reporting)?;
            Ok(None)
        }
    }
}

pub(crate) fn store_artifact_json<M: Serialize>(
    cache: &DocumentCache,
    key: &ArtifactCacheKey,
    metadata: &M,
    files: &[(&str, &Path)],
) -> Result<(), DocsightError> {
    let encoded = serde_json::to_vec(metadata).map_err(output_serialization_error)?;
    let _ = cache.put_artifact(key, &encoded, files)?;
    Ok(())
}

pub(crate) fn is_sandbox_artifact_cache_requested() -> bool {
    std::env::var_os(ARTIFACT_CACHE_ENV).is_some_and(|value| value == "1")
        && std::env::var_os(docsight_core::SANDBOX_ARTIFACT_STAGE_ENV)
            .is_some_and(|value| !value.is_empty())
}

pub(crate) fn write_staged_cache_meta(meta: &StagedCacheMeta) -> Result<(), DocsightError> {
    if !is_sandbox_artifact_cache_requested() {
        return Ok(());
    }
    let Some(stage) = std::env::var_os(docsight_core::SANDBOX_ARTIFACT_STAGE_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    else {
        return Ok(());
    };
    let encoded = serde_json::to_vec(meta).map_err(output_serialization_error)?;
    write_new(&stage.join(STAGED_CACHE_META_FILE), &encoded)
}

pub(crate) fn read_staged_cache_meta(
    stage: &Path,
) -> Result<Option<StagedCacheMeta>, DocsightError> {
    let path = stage.join(STAGED_CACHE_META_FILE);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(DocsightError::Io { path, source }),
    };
    if !metadata.file_type().is_file() {
        return Err(DocsightError::VerificationFailed {
            message: "sandbox cache metadata must be a regular file".to_owned(),
        });
    }
    let mut file = File::open(&path).map_err(|source| DocsightError::Io {
        path: path.clone(),
        source,
    })?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|source| DocsightError::Io {
            path: path.clone(),
            source,
        })?;
    let meta =
        serde_json::from_slice(&bytes).map_err(|error| DocsightError::VerificationFailed {
            message: format!("sandbox cache metadata is invalid: {error}"),
        })?;
    Ok(Some(meta))
}

#[derive(Deserialize)]
struct ManifestFile {
    destination: String,
    staged: String,
    sha256: String,
    bytes: u64,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum ManifestEntry {
    File {
        file: ManifestFile,
    },
    Group {
        files: Vec<ManifestFile>,
    },
    Directory {
        destination: String,
        staged: String,
        members: Vec<String>,
    },
}

pub(crate) struct ResolvedStagedFile {
    pub(crate) path: PathBuf,
    pub(crate) sha256: String,
    pub(crate) bytes: u64,
}

pub(crate) struct ResolvedStagedDir {
    pub(crate) directory: PathBuf,
    pub(crate) members: Vec<String>,
}

pub(crate) struct ResolvedStagedManifest {
    pub(crate) files: BTreeMap<String, ResolvedStagedFile>,
    pub(crate) directories: BTreeMap<String, ResolvedStagedDir>,
}

pub(crate) fn read_staged_manifest(stage: &Path) -> Result<ResolvedStagedManifest, DocsightError> {
    let mut resolved = ResolvedStagedManifest {
        files: BTreeMap::new(),
        directories: BTreeMap::new(),
    };
    let manifest_path = stage.join(STAGED_MANIFEST_FILE);
    let file = match File::open(&manifest_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(resolved),
        Err(source) => {
            return Err(DocsightError::Io {
                path: manifest_path,
                source,
            });
        }
    };
    let reader = BufReader::with_capacity(STREAM_BUFFER_BYTES, file);
    for line in reader.lines() {
        let line = line.map_err(|source| DocsightError::Io {
            path: manifest_path.clone(),
            source,
        })?;
        if line.is_empty() {
            continue;
        }
        let entry: ManifestEntry =
            serde_json::from_str(&line).map_err(|error| DocsightError::VerificationFailed {
                message: format!("staged artifact manifest entry is invalid: {error}"),
            })?;
        match entry {
            ManifestEntry::File { file } => {
                validate_artifact_member_name(&file.staged)?;
                let path = stage.join(&file.staged);
                resolved.files.insert(
                    file.destination,
                    ResolvedStagedFile {
                        path,
                        sha256: file.sha256,
                        bytes: file.bytes,
                    },
                );
            }
            ManifestEntry::Group { files } => {
                for file in files {
                    validate_artifact_member_name(&file.staged)?;
                    let path = stage.join(&file.staged);
                    resolved.files.insert(
                        file.destination,
                        ResolvedStagedFile {
                            path,
                            sha256: file.sha256,
                            bytes: file.bytes,
                        },
                    );
                }
            }
            ManifestEntry::Directory {
                destination,
                staged,
                members,
            } => {
                validate_artifact_member_name(&staged)?;
                for member in &members {
                    validate_artifact_member_name(member)?;
                }
                resolved.directories.insert(
                    destination,
                    ResolvedStagedDir {
                        directory: stage.join(&staged),
                        members,
                    },
                );
            }
        }
    }
    Ok(resolved)
}

pub(crate) fn verify_file_sha256_and_len(
    path: &Path,
    expected_sha256: &str,
    expected_len: u64,
) -> Result<(), DocsightError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !metadata.file_type().is_file() {
        return Err(DocsightError::VerificationFailed {
            message: format!("artifact file is not a regular file: {}", path.display()),
        });
    }
    let mut file = File::open(path).map_err(|source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut buffer = vec![0_u8; STREAM_BUFFER_BYTES];
    let mut hasher = Sha256::new();
    let mut total = 0_u64;
    loop {
        let read = match file.read(&mut buffer) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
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
        total =
            total
                .checked_add(read as u64)
                .ok_or_else(|| DocsightError::VerificationFailed {
                    message: "artifact byte count overflow".to_owned(),
                })?;
        hasher.update(&buffer[..read]);
    }
    let actual_sha256: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if total != expected_len || actual_sha256 != expected_sha256 {
        return Err(DocsightError::VerificationFailed {
            message: format!("artifact digest or length mismatch for {}", path.display()),
        });
    }
    Ok(())
}

pub(crate) fn copy_file_to_tempfile(
    source: &Path,
    mut target: tempfile::NamedTempFile,
) -> Result<tempfile::NamedTempFile, DocsightError> {
    let mut input = File::open(source).map_err(|source_err| DocsightError::Io {
        path: source.to_path_buf(),
        source: source_err,
    })?;
    io::copy(&mut input, target.as_file_mut()).map_err(|source_err| DocsightError::Io {
        path: target.path().to_path_buf(),
        source: source_err,
    })?;
    target
        .as_file()
        .sync_all()
        .map_err(|source_err| DocsightError::Io {
            path: target.path().to_path_buf(),
            source: source_err,
        })?;
    Ok(target)
}

pub(crate) fn running_executable() -> Result<PathBuf, DocsightError> {
    #[cfg(target_os = "linux")]
    {
        Ok(PathBuf::from("/proc/self/exe"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::current_exe().map_err(|source| DocsightError::Io {
            path: PathBuf::from("<current-executable>"),
            source,
        })
    }
}

pub(crate) fn running_executable_sha256() -> Result<String, DocsightError> {
    cached_executable_sha256(&running_executable()?)
}

fn read_bounded(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, DocsightError> {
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
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > limit {
        return Err(DocsightError::ResourceLimit {
            resource: format!("cache file bytes ({})", path.display()),
            limit,
        });
    }
    Ok(Some(bytes))
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), DocsightError> {
    let io_error = |source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut file = create_write_only(path).map_err(io_error)?;
    file.write_all(bytes).map_err(io_error)
}

fn create_write_only(path: &Path) -> io::Result<File> {
    File::options().write(true).create_new(true).open(path)
}

fn path_text(path: &Path) -> Result<String, DocsightError> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        handoff_failure(format!(
            "cache handoff path {} is not valid UTF-8",
            path.display()
        ))
    })
}

fn handoff_failure(message: impl Into<String>) -> DocsightError {
    DocsightError::BackendFailure {
        backend: "docsight-cache".to_owned(),
        message: message.into(),
    }
}
