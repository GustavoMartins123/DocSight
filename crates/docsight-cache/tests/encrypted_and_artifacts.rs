use docsight_cache::{
    ArtifactBucket, ArtifactLookup, CacheConfig, DocumentCache, ENCRYPTION_META_FILE,
    EngineIdentity, EntryProducer, Lookup, SecretBytes, SidecarLookup, StoreOutcome,
};
use docsight_core::{DocsightError, DocumentFormat, DocumentSource};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn engine(fill: char) -> EngineIdentity {
    EngineIdentity {
        executable_sha256: fill.to_string().repeat(64),
        engine_version: "0.0.1-test".to_owned(),
        ir_schema_version: docsight_core::IR_SCHEMA_VERSION.to_owned(),
        layout_profile: "semantic-ir-v1/docx-normalized-v1".to_owned(),
        layout_font_fingerprint: "fonts-test".to_owned(),
    }
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/validation")
        .join(name)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn open_cache(
    dir: &Path,
    fill: char,
    key: Option<&[u8]>,
    max_bytes: Option<u64>,
    max_entries: Option<u64>,
) -> Result<DocumentCache, DocsightError> {
    DocumentCache::open(
        &CacheConfig {
            directory: dir.to_path_buf(),
            max_bytes,
            max_entries,
            encryption_key: key.map(|bytes| SecretBytes::new(bytes.to_vec())),
        },
        engine(fill),
    )
}

fn collect_files(root: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for item in fs::read_dir(root)? {
        let item = item?;
        let path = item.path();
        if path.is_dir() {
            collect_files(&path, out)?;
        } else if path.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[test]
fn encrypted_cache_roundtrips_ir_sidecars_and_all_artifact_buckets() -> TestResult {
    let dir = tempfile::tempdir()?;
    let cache_dir = dir.path().join("enc-cache");
    let source = DocumentSource::open_with_optional_limit(fixture("sample_headings.docx"), None)?;
    let doc = docsight_ingest::ingest(&source)?;
    let passphrase = b"correct-horse-battery-staple-cache-key";
    let secret_marker = b"TOP_SECRET_ARTIFACT_PAYLOAD_MARKER_94827";
    let doc_text_marker = doc
        .blocks
        .iter()
        .find_map(|block| {
            let text = block.text();
            (text.len() >= 12).then(|| text.as_bytes().to_vec())
        })
        .ok_or("expected sample document text block")?;

    let cache = open_cache(&cache_dir, 'a', Some(passphrase), None, None)?;
    assert!(cache.is_encrypted());
    assert!(cache_dir.join("v1").join(ENCRYPTION_META_FILE).is_file());

    let ir_key = cache.key_for_with_password(&source, b"pdf-secret-pw-123");
    assert_eq!(
        cache.put(&ir_key, &doc, EntryProducer::InProcess)?,
        StoreOutcome::Stored
    );

    let wrong_pw_key = cache.key_for_with_password(&source, b"wrong-pw-456");
    assert_eq!(cache.get(&wrong_pw_key)?, Lookup::Miss);
    assert_eq!(cache.get(&cache.key_for(&source))?, Lookup::Miss);
    assert!(matches!(cache.get(&ir_key)?, Lookup::Hit(_)));
    assert!(matches!(
        cache.get_search_reader(&ir_key)?,
        SidecarLookup::Hit(_)
    ));
    assert!(matches!(
        cache.get_spatial_reader(&ir_key)?,
        SidecarLookup::Hit(_)
    ));

    let payload_dir = dir.path().join("payloads");
    fs::create_dir_all(&payload_dir)?;
    let payload_file = payload_dir.join("sample.bin");
    fs::write(&payload_file, secret_marker)?;

    for bucket in ArtifactBucket::ALL {
        let key = cache.artifact_key(
            bucket,
            vec![(source.format(), source.sha256().to_owned())],
            sha256_hex(bucket.dir_name().as_bytes()),
            &[(b"pdf", b"pdf-secret-pw-123")],
        );
        let meta = format!(
            r#"{{"bucket":"{}","marker":"TOP_SECRET_META"}}"#,
            bucket.dir_name()
        );
        assert_eq!(
            cache.put_artifact(&key, meta.as_bytes(), &[("item.bin", &payload_file)])?,
            StoreOutcome::Stored
        );
        let extract_dir = dir.path().join(format!("extract-{}", bucket.dir_name()));
        fs::create_dir_all(&extract_dir)?;
        match cache.get_artifact(&key, &extract_dir)? {
            ArtifactLookup::Hit(hit) => {
                assert_eq!(hit.metadata, meta.as_bytes());
                assert_eq!(hit.files.len(), 1);
                assert_eq!(hit.files[0].0, "item.bin");
                assert_eq!(fs::read(&hit.files[0].1)?, secret_marker);
            }
            other => {
                return Err(format!("expected artifact hit for {bucket:?}, got {other:?}").into());
            }
        }
    }

    let mut all_files = Vec::new();
    collect_files(&cache_dir, &mut all_files)?;
    assert!(!all_files.is_empty());
    for file in &all_files {
        let content = fs::read(file)?;
        assert!(
            !contains_subslice(&content, passphrase),
            "passphrase leaked in {}",
            file.display()
        );
        assert!(
            !contains_subslice(&content, b"pdf-secret-pw-123"),
            "document password leaked in {}",
            file.display()
        );
        assert!(
            !contains_subslice(&content, secret_marker),
            "artifact payload leaked in {}",
            file.display()
        );
        assert!(
            !contains_subslice(&content, b"TOP_SECRET_META"),
            "artifact metadata leaked in {}",
            file.display()
        );
        assert!(
            !contains_subslice(&content, &doc_text_marker),
            "document text leaked in {}",
            file.display()
        );
    }

    let stats = cache.stats()?;
    assert!(stats.encrypted);
    assert_eq!(stats.entries, 1);
    assert_eq!(stats.artifact_entries, ArtifactBucket::ALL.len() as u64);
    assert_eq!(
        stats.current_engine_entries,
        1 + ArtifactBucket::ALL.len() as u64
    );
    assert_eq!(stats.unreadable_entries, 0);

    let verify = cache.verify()?;
    assert_eq!(verify.checked, 1 + ArtifactBucket::ALL.len() as u64);
    assert_eq!(verify.valid, 1 + ArtifactBucket::ALL.len() as u64);
    assert!(verify.quarantined.is_empty());

    assert!(matches!(
        open_cache(&cache_dir, 'a', Some(b"wrong-cache-key"), None, None),
        Err(DocsightError::VerificationFailed { .. })
    ));
    assert!(matches!(
        open_cache(&cache_dir, 'a', None, None, None),
        Err(DocsightError::InvalidArgument { .. })
    ));

    let clear = cache.clear()?;
    assert_eq!(clear.removed_entries, 1 + ArtifactBucket::ALL.len() as u64);
    assert!(cache_dir.join("v1").join(ENCRYPTION_META_FILE).is_file());
    assert!(matches!(
        open_cache(&cache_dir, 'a', None, None, None),
        Err(DocsightError::InvalidArgument { .. })
    ));
    Ok(())
}

#[test]
fn plaintext_cache_rejects_encryption_key() -> TestResult {
    let dir = tempfile::tempdir()?;
    let cache_dir = dir.path().join("plain-cache");
    let source = DocumentSource::open_with_optional_limit(fixture("sample_headings.docx"), None)?;
    let doc = docsight_ingest::ingest(&source)?;
    let plain = open_cache(&cache_dir, 'a', None, None, None)?;
    assert!(!plain.is_encrypted());
    assert_eq!(
        plain.put(&plain.key_for(&source), &doc, EntryProducer::InProcess)?,
        StoreOutcome::Stored
    );
    assert!(matches!(
        open_cache(&cache_dir, 'a', Some(b"some-key"), None, None),
        Err(DocsightError::InvalidArgument { .. })
    ));
    Ok(())
}

#[test]
fn encrypted_artifact_single_bit_tamper_quarantines() -> TestResult {
    let dir = tempfile::tempdir()?;
    let cache_dir = dir.path().join("tamper-cache");
    let cache = open_cache(&cache_dir, 'a', Some(b"tamper-key"), None, None)?;
    let payload_file = dir.path().join("out.png");
    fs::write(&payload_file, b"\x89PNG\r\n\x1a\nsample-raster-bytes")?;
    let key = cache.artifact_key(
        ArtifactBucket::Raster,
        vec![(DocumentFormat::Pdf, "1".repeat(64))],
        "2".repeat(64),
        &[],
    );
    assert_eq!(
        cache.put_artifact(&key, b"{}", &[("page.png", &payload_file)])?,
        StoreOutcome::Stored
    );

    let bucket_dir = cache_dir.join("v1").join("artifacts").join("raster");
    let entry_path = fs::read_dir(&bucket_dir)?
        .next()
        .ok_or("artifact file")??
        .path();
    let original = fs::read(&entry_path)?;
    let mut tampered = original;
    let mid = tampered.len() / 2;
    tampered[mid] ^= 0x01;
    fs::write(&entry_path, &tampered)?;

    let extract_dir = dir.path().join("extract");
    fs::create_dir_all(&extract_dir)?;
    assert!(matches!(
        cache.get_artifact(&key, &extract_dir)?,
        ArtifactLookup::Quarantined(_)
    ));
    assert_eq!(fs::read_dir(&extract_dir)?.count(), 0);
    assert_eq!(cache.stats()?.artifact_entries, 0);
    assert_eq!(cache.stats()?.quarantined_files, 1);
    Ok(())
}

#[test]
fn artifact_option_isolation_and_combined_lru_eviction() -> TestResult {
    let dir = tempfile::tempdir()?;
    let cache_dir = dir.path().join("lru-cache");
    let cache = open_cache(&cache_dir, 'a', None, None, Some(2))?;
    let f1 = dir.path().join("f1.bin");
    let f2 = dir.path().join("f2.bin");
    let f3 = dir.path().join("f3.bin");
    fs::write(&f1, b"artifact-one")?;
    fs::write(&f2, b"artifact-two")?;
    fs::write(&f3, b"artifact-three")?;

    let k1 = cache.artifact_key(
        ArtifactBucket::Raster,
        vec![(DocumentFormat::Pdf, "a".repeat(64))],
        sha256_hex(b"dpi=72"),
        &[],
    );
    let k2 = cache.artifact_key(
        ArtifactBucket::Raster,
        vec![(DocumentFormat::Pdf, "a".repeat(64))],
        sha256_hex(b"dpi=144"),
        &[],
    );
    let k3 = cache.artifact_key(
        ArtifactBucket::Crop,
        vec![(DocumentFormat::Pdf, "a".repeat(64))],
        sha256_hex(b"dpi=144"),
        &[],
    );

    assert_eq!(
        cache.put_artifact(&k1, b"{\"dpi\":72}", &[("page.png", &f1)])?,
        StoreOutcome::Stored
    );
    assert_eq!(
        cache.put_artifact(&k2, b"{\"dpi\":144}", &[("page.png", &f2)])?,
        StoreOutcome::Stored
    );
    let e1 = dir.path().join("e1");
    fs::create_dir_all(&e1)?;
    assert!(matches!(
        cache.get_artifact(&k1, &e1)?,
        ArtifactLookup::Hit(_)
    ));

    assert_eq!(
        cache.put_artifact(&k3, b"{\"crop\":true}", &[("crop.png", &f3)])?,
        StoreOutcome::Stored
    );
    let stats = cache.stats()?;
    assert_eq!(stats.artifact_entries, 2);
    let e2 = dir.path().join("e2");
    fs::create_dir_all(&e2)?;
    assert!(matches!(
        cache.get_artifact(&k2, &e2)?,
        ArtifactLookup::Miss
    ));
    let e3 = dir.path().join("e3");
    fs::create_dir_all(&e3)?;
    assert!(matches!(
        cache.get_artifact(&k3, &e3)?,
        ArtifactLookup::Hit(_)
    ));
    Ok(())
}

#[test]
fn missing_encryption_meta_over_encrypted_entries_fails_closed() -> TestResult {
    let dir = tempfile::tempdir()?;
    let cache_dir = dir.path().join("orphaned-enc-cache");
    let source = DocumentSource::open_with_optional_limit(fixture("sample_headings.docx"), None)?;
    let doc = docsight_ingest::ingest(&source)?;
    let passphrase = b"orphaned-meta-passphrase";

    let cache = open_cache(&cache_dir, 'a', Some(passphrase), None, None)?;
    let key = cache.key_for(&source);
    assert_eq!(
        cache.put(&key, &doc, EntryProducer::InProcess)?,
        StoreOutcome::Stored
    );
    drop(cache);

    let meta_path = cache_dir.join("v1").join(ENCRYPTION_META_FILE);
    fs::remove_file(&meta_path)?;

    assert!(matches!(
        open_cache(&cache_dir, 'a', Some(passphrase), None, None),
        Err(DocsightError::VerificationFailed { .. })
    ));
    assert!(!meta_path.exists());
    Ok(())
}

#[test]
fn encrypted_sidecar_single_bit_tamper_quarantines() -> TestResult {
    let dir = tempfile::tempdir()?;
    let cache_dir = dir.path().join("sidecar-tamper-cache");
    let source = DocumentSource::open_with_optional_limit(fixture("sample_headings.docx"), None)?;
    let doc = docsight_ingest::ingest(&source)?;
    let cache = open_cache(&cache_dir, 'a', Some(b"sidecar-tamper-key"), None, None)?;
    let key = cache.key_for(&source);
    assert_eq!(
        cache.put(&key, &doc, EntryProducer::InProcess)?,
        StoreOutcome::Stored
    );

    let indexes_dir = cache_dir.join("v1").join("indexes");
    for suffix in [".search.bine", ".spatial.bine"] {
        let sidecar_path = fs::read_dir(&indexes_dir)?
            .filter_map(Result::ok)
            .map(|item| item.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(suffix))
            })
            .ok_or("missing encrypted sidecar")?;
        let mut bytes = fs::read(&sidecar_path)?;
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x01;
        fs::write(&sidecar_path, &bytes)?;
    }

    assert!(matches!(
        cache.get_search_reader(&key)?,
        SidecarLookup::Quarantined(_)
    ));
    assert!(matches!(
        cache.get_spatial_reader(&key)?,
        SidecarLookup::Quarantined(_)
    ));
    assert_eq!(cache.stats()?.quarantined_files, 2);
    Ok(())
}
