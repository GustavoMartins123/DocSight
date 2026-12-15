use crate::DocsightError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use tempfile::{Builder, NamedTempFile};

pub const SANDBOX_ARTIFACT_STAGE_ENV: &str = "DOCSIGHT_SANDBOX_ARTIFACT_STAGE";
const STAGE_MANIFEST_FILE: &str = "manifest.json";
const STAGE_MANIFEST_LIMIT: u64 = 1_048_576;

#[derive(Serialize, Deserialize)]
struct StagedFile {
    destination: String,
    staged: String,
    sha256: String,
    bytes: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum StagedArtifact {
    File {
        file: StagedFile,
    },
    Group {
        files: Vec<StagedFile>,
    },
    Directory {
        destination: String,
        staged: String,
        members: Vec<String>,
    },
}

pub fn validate_artifact_paths(sources: &[&Path], outputs: &[&Path]) -> Result<(), DocsightError> {
    let mut existing_sources = Vec::with_capacity(sources.len());
    for source in sources {
        if source_exists(source)? {
            existing_sources.push(*source);
        }
    }
    let mut targets = Vec::with_capacity(outputs.len());

    for output in outputs {
        let target = prospective_output_path(output)?;
        match fs::symlink_metadata(output) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                if aliases_any(output, &existing_sources)? {
                    return Err(artifact_conflict(output));
                }
                return Err(invalid_artifact(format!(
                    "artifact output must not be a symbolic link: {}",
                    output.display()
                )));
            }
            Ok(metadata) if !metadata.is_file() => {
                return Err(invalid_artifact(format!(
                    "artifact output must be a regular file: {}",
                    output.display()
                )));
            }
            Ok(metadata) => {
                if aliases_any(output, &existing_sources)? {
                    return Err(artifact_conflict(output));
                }
                if metadata.permissions().readonly() {
                    return Err(invalid_artifact(format!(
                        "artifact output is read-only: {}",
                        output.display()
                    )));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(DocsightError::Io {
                    path: output.to_path_buf(),
                    source,
                });
            }
        }
        targets.push(target);
    }

    for left in 0..outputs.len() {
        for right in left + 1..outputs.len() {
            if targets[left] == targets[right] || aliases_any(outputs[left], &[outputs[right]])? {
                return Err(invalid_artifact(format!(
                    "artifact outputs must be distinct: {} and {}",
                    outputs[left].display(),
                    outputs[right].display()
                )));
            }
        }
    }

    Ok(())
}

pub fn validate_new_artifact_directory(path: &Path) -> Result<(), DocsightError> {
    let target = prospective_output_path(path)?;
    match fs::symlink_metadata(path) {
        Ok(_) => Err(invalid_artifact(format!(
            "artifact output directory already exists: {}",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = target.parent().ok_or_else(|| {
                invalid_artifact("artifact output directory has no parent".to_owned())
            })?;
            let metadata = fs::metadata(parent).map_err(|source| DocsightError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
            if !metadata.is_dir() {
                return Err(invalid_artifact(format!(
                    "artifact output parent is not a directory: {}",
                    parent.display()
                )));
            }
            Ok(())
        }
        Err(source) => Err(DocsightError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

pub fn write_all(path: &Path, bytes: &[u8]) -> Result<(), DocsightError> {
    if let Some(stage) = staging_directory() {
        let file = stage_file_entry(&stage, path, bytes)?;
        return append_manifest(&stage, StagedArtifact::File { file });
    }
    publish_file(path, bytes)
}

fn publish_file(path: &Path, bytes: &[u8]) -> Result<(), DocsightError> {
    validate_artifact_paths(&[], &[path])?;
    let target = prospective_output_path(path)?;
    let parent = target
        .parent()
        .ok_or_else(|| invalid_artifact("artifact output has no parent directory".to_owned()))?;
    let temporary = stage_file(parent, bytes)?;
    temporary
        .persist(&target)
        .map_err(|error| DocsightError::Io {
            path: target.clone(),
            source: error.error,
        })?;
    Ok(())
}

pub fn write_all_group(entries: &[(&Path, &[u8])]) -> Result<(), DocsightError> {
    if let Some(stage) = staging_directory() {
        if entries.is_empty() {
            return Ok(());
        }
        let mut files = Vec::with_capacity(entries.len());
        for (path, bytes) in entries {
            files.push(stage_file_entry(&stage, path, bytes)?);
        }
        return append_manifest(&stage, StagedArtifact::Group { files });
    }
    write_all_group_impl(entries, None)
}

fn write_all_group_impl(
    entries: &[(&Path, &[u8])],
    fail_publish_at: Option<usize>,
) -> Result<(), DocsightError> {
    if entries.is_empty() {
        return Ok(());
    }
    let outputs = entries.iter().map(|(path, _)| *path).collect::<Vec<_>>();
    validate_artifact_paths(&[], &outputs)?;

    let mut staged = Vec::with_capacity(entries.len());
    let mut targets = Vec::with_capacity(entries.len());
    for (path, bytes) in entries {
        let target = prospective_output_path(path)?;
        let parent = target.parent().ok_or_else(|| {
            invalid_artifact("artifact output has no parent directory".to_owned())
        })?;
        staged.push(stage_file(parent, bytes)?);
        targets.push(target);
    }

    let mut backups = Vec::with_capacity(targets.len());
    for target in &targets {
        let backup = if target.exists() {
            let parent = target.parent().ok_or_else(|| {
                invalid_artifact("artifact output has no parent directory".to_owned())
            })?;
            Some(backup_file(target, parent)?)
        } else {
            None
        };
        backups.push(backup);
    }

    let mut published = 0_usize;
    for (index, (target, temporary)) in targets.iter().zip(staged).enumerate() {
        if fail_publish_at == Some(index) {
            let publish_error = DocsightError::Io {
                path: target.clone(),
                source: io::Error::other("injected artifact publication failure"),
            };
            return Err(rollback_group(&targets, backups, published, publish_error));
        }
        match temporary.persist(target) {
            Ok(_) => published = index + 1,
            Err(error) => {
                let publish_error = DocsightError::Io {
                    path: targets[index].clone(),
                    source: error.error,
                };
                return Err(rollback_group(&targets, backups, published, publish_error));
            }
        }
    }

    for backup in backups.into_iter().flatten() {
        let path = backup.path().to_path_buf();
        backup
            .close()
            .map_err(|source| DocsightError::Io { path, source })?;
    }
    Ok(())
}

pub fn write_directory_atomic(
    path: &Path,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<(), DocsightError> {
    if let Some(stage) = staging_directory() {
        return stage_directory_entry(&stage, path, files);
    }
    publish_directory(path, files)
}

fn publish_directory(path: &Path, files: &BTreeMap<String, Vec<u8>>) -> Result<(), DocsightError> {
    validate_new_artifact_directory(path)?;
    let target = prospective_output_path(path)?;
    let parent = target
        .parent()
        .ok_or_else(|| invalid_artifact("artifact output directory has no parent".to_owned()))?;
    let staging = Builder::new()
        .prefix(".docsight-artifacts-")
        .tempdir_in(parent)
        .map_err(|source| DocsightError::Io {
            path: parent.to_path_buf(),
            source,
        })?;

    for (name, bytes) in files {
        validate_member_name(name)?;
        let destination = staging.path().join(name);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)
            .map_err(|source| DocsightError::Io {
                path: destination.clone(),
                source,
            })?;
        file.write_all(bytes).map_err(|source| DocsightError::Io {
            path: destination.clone(),
            source,
        })?;
        file.sync_all().map_err(|source| DocsightError::Io {
            path: destination.clone(),
            source,
        })?;
    }

    let staging_path = staging.keep();
    if let Err(source) = fs::symlink_metadata(&target) {
        if source.kind() != io::ErrorKind::NotFound {
            let cleanup = fs::remove_dir_all(&staging_path);
            let mut message = source.to_string();
            if let Err(cleanup_error) = cleanup {
                message.push_str(&format!("; staging cleanup failed: {cleanup_error}"));
            }
            return Err(DocsightError::Io {
                path: target,
                source: io::Error::other(message),
            });
        }
    } else {
        let cleanup = fs::remove_dir_all(&staging_path);
        let message = match cleanup {
            Ok(()) => invalid_artifact(format!(
                "artifact output directory already exists: {}",
                target.display()
            )),
            Err(cleanup_error) => DocsightError::Io {
                path: staging_path,
                source: io::Error::other(format!(
                    "artifact output directory already exists: {}; staging cleanup failed: {cleanup_error}",
                    target.display()
                )),
            },
        };
        return Err(message);
    }
    if let Err(source) = fs::rename(&staging_path, &target) {
        let cleanup = fs::remove_dir_all(&staging_path);
        let mut message = source.to_string();
        if let Err(cleanup_error) = cleanup {
            message.push_str(&format!("; staging cleanup failed: {cleanup_error}"));
        }
        return Err(DocsightError::Io {
            path: target,
            source: io::Error::other(message),
        });
    }
    Ok(())
}

pub fn publish_staged_artifacts(stage: &Path, allowed: &[String]) -> Result<(), DocsightError> {
    for entry in read_manifest(stage)? {
        match entry {
            StagedArtifact::File { file } => {
                ensure_allowed_destination(&file.destination, allowed)?;
                let bytes = read_staged_blob(stage, &file)?;
                publish_file(Path::new(&file.destination), &bytes)?;
            }
            StagedArtifact::Group { files } => {
                let mut owned = Vec::with_capacity(files.len());
                for file in files {
                    ensure_allowed_destination(&file.destination, allowed)?;
                    let bytes = read_staged_blob(stage, &file)?;
                    owned.push((PathBuf::from(file.destination), bytes));
                }
                let entries = owned
                    .iter()
                    .map(|(path, bytes)| (path.as_path(), bytes.as_slice()))
                    .collect::<Vec<_>>();
                write_all_group_impl(&entries, None)?;
            }
            StagedArtifact::Directory {
                destination,
                staged,
                members,
            } => {
                ensure_allowed_destination(&destination, allowed)?;
                validate_member_name(&staged)?;
                let directory = stage.join(&staged);
                let mut files = BTreeMap::new();
                for name in members {
                    validate_member_name(&name)?;
                    let path = directory.join(&name);
                    let bytes = fs::read(&path).map_err(|source| DocsightError::Io {
                        path: path.clone(),
                        source,
                    })?;
                    files.insert(name, bytes);
                }
                publish_directory(Path::new(&destination), &files)?;
            }
        }
    }
    Ok(())
}

fn staging_directory() -> Option<PathBuf> {
    std::env::var_os(SANDBOX_ARTIFACT_STAGE_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn destination_text(path: &Path) -> Result<String, DocsightError> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        invalid_artifact(format!(
            "artifact output path is not valid UTF-8: {}",
            path.display()
        ))
    })
}

fn stage_file_entry(
    stage: &Path,
    destination: &Path,
    bytes: &[u8],
) -> Result<StagedFile, DocsightError> {
    let destination = destination_text(destination)?;
    let (staged, sha256, len) = stage_blob(stage, bytes)?;
    Ok(StagedFile {
        destination,
        staged,
        sha256,
        bytes: len,
    })
}

fn stage_directory_entry(
    stage: &Path,
    destination: &Path,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<(), DocsightError> {
    let destination = destination_text(destination)?;
    let staging = Builder::new()
        .prefix("dir-")
        .tempdir_in(stage)
        .map_err(|source| DocsightError::Io {
            path: stage.to_path_buf(),
            source,
        })?;
    let mut members = Vec::with_capacity(files.len());
    for (name, bytes) in files {
        validate_member_name(name)?;
        let member = staging.path().join(name);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&member)
            .map_err(|source| DocsightError::Io {
                path: member.clone(),
                source,
            })?;
        file.write_all(bytes).map_err(|source| DocsightError::Io {
            path: member.clone(),
            source,
        })?;
        file.sync_all().map_err(|source| DocsightError::Io {
            path: member.clone(),
            source,
        })?;
        members.push(name.clone());
    }
    let staged_path = staging.keep();
    let staged = staged_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid_artifact("staged artifact directory has no name".to_owned()))?
        .to_owned();
    append_manifest(
        stage,
        StagedArtifact::Directory {
            destination,
            staged,
            members,
        },
    )
}

fn stage_blob(stage: &Path, bytes: &[u8]) -> Result<(String, String, u64), DocsightError> {
    let mut temporary = Builder::new()
        .prefix("artifact-")
        .tempfile_in(stage)
        .map_err(|source| DocsightError::Io {
            path: stage.to_path_buf(),
            source,
        })?;
    temporary
        .write_all(bytes)
        .map_err(|source| DocsightError::Io {
            path: temporary.path().to_path_buf(),
            source,
        })?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|source| DocsightError::Io {
            path: temporary.path().to_path_buf(),
            source,
        })?;
    let staged_path = temporary
        .keep()
        .map_err(|error| DocsightError::Io {
            path: stage.to_path_buf(),
            source: error.error,
        })?
        .1;
    let staged = staged_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid_artifact("staged artifact has no name".to_owned()))?
        .to_owned();
    let len = u64::try_from(bytes.len()).map_err(|_| {
        invalid_artifact("staged artifact byte length is outside the supported range".to_owned())
    })?;
    Ok((staged, crate::sha256_hex(bytes), len))
}

fn append_manifest(stage: &Path, entry: StagedArtifact) -> Result<(), DocsightError> {
    let mut entries = read_manifest(stage)?;
    entries.push(entry);
    let bytes = serde_json::to_vec(&entries).map_err(|error| DocsightError::BackendFailure {
        backend: "docsight-artifacts".to_owned(),
        message: error.to_string(),
    })?;
    let manifest = stage.join(STAGE_MANIFEST_FILE);
    let mut temporary = Builder::new()
        .prefix("manifest-")
        .tempfile_in(stage)
        .map_err(|source| DocsightError::Io {
            path: stage.to_path_buf(),
            source,
        })?;
    temporary
        .write_all(&bytes)
        .map_err(|source| DocsightError::Io {
            path: temporary.path().to_path_buf(),
            source,
        })?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|source| DocsightError::Io {
            path: temporary.path().to_path_buf(),
            source,
        })?;
    temporary
        .persist(&manifest)
        .map_err(|error| DocsightError::Io {
            path: manifest.clone(),
            source: error.error,
        })?;
    Ok(())
}

fn read_manifest(stage: &Path) -> Result<Vec<StagedArtifact>, DocsightError> {
    let manifest = stage.join(STAGE_MANIFEST_FILE);
    let file = match File::open(&manifest) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(DocsightError::Io {
                path: manifest,
                source,
            });
        }
    };
    let mut text = String::new();
    file.take(STAGE_MANIFEST_LIMIT.saturating_add(1))
        .read_to_string(&mut text)
        .map_err(|source| DocsightError::Io {
            path: manifest.clone(),
            source,
        })?;
    if u64::try_from(text.len()).unwrap_or(u64::MAX) > STAGE_MANIFEST_LIMIT {
        return Err(DocsightError::ResourceLimit {
            resource: "sandbox artifact manifest bytes".to_owned(),
            limit: STAGE_MANIFEST_LIMIT,
        });
    }
    serde_json::from_str(&text).map_err(|error| DocsightError::VerificationFailed {
        message: format!("sandbox artifact manifest is invalid: {error}"),
    })
}

fn read_staged_blob(stage: &Path, file: &StagedFile) -> Result<Vec<u8>, DocsightError> {
    validate_member_name(&file.staged)?;
    let path = stage.join(&file.staged);
    let bytes = fs::read(&path).map_err(|source| DocsightError::Io {
        path: path.clone(),
        source,
    })?;
    let len = u64::try_from(bytes.len()).map_err(|_| {
        invalid_artifact("staged artifact byte length is outside the supported range".to_owned())
    })?;
    if len != file.bytes || crate::sha256_hex(&bytes) != file.sha256 {
        return Err(DocsightError::VerificationFailed {
            message: format!(
                "staged artifact failed integrity verification: {}",
                file.destination
            ),
        });
    }
    Ok(bytes)
}

fn ensure_allowed_destination(destination: &str, allowed: &[String]) -> Result<(), DocsightError> {
    if allowed.iter().any(|value| value == destination) {
        Ok(())
    } else {
        Err(DocsightError::VerificationFailed {
            message: format!("staged artifact destination was not requested: {destination}"),
        })
    }
}

fn source_exists(path: &Path) -> Result<bool, DocsightError> {
    match fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(DocsightError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn prospective_output_path(path: &Path) -> Result<PathBuf, DocsightError> {
    let name = path.file_name().ok_or_else(|| {
        invalid_artifact(format!(
            "artifact output must name a file or directory: {}",
            path.display()
        ))
    })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent).map_err(|source| DocsightError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let metadata = fs::metadata(&parent).map_err(|source| DocsightError::Io {
        path: parent.clone(),
        source,
    })?;
    if !metadata.is_dir() {
        return Err(invalid_artifact(format!(
            "artifact output parent is not a directory: {}",
            parent.display()
        )));
    }
    Ok(parent.join(name))
}

fn aliases_any(left: &Path, rights: &[&Path]) -> Result<bool, DocsightError> {
    for right in rights {
        match same_file::is_same_file(left, right) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(DocsightError::Io {
                    path: left.to_path_buf(),
                    source,
                });
            }
        }
    }
    Ok(false)
}

fn artifact_conflict(path: &Path) -> DocsightError {
    invalid_artifact(format!(
        "artifact output must not alias the source document: {}",
        path.display()
    ))
}

fn invalid_artifact(message: String) -> DocsightError {
    DocsightError::InvalidArgument { message }
}

fn stage_file(parent: &Path, bytes: &[u8]) -> Result<NamedTempFile, DocsightError> {
    let mut temporary = Builder::new()
        .prefix(".docsight-stage-")
        .tempfile_in(parent)
        .map_err(|source| DocsightError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    temporary
        .write_all(bytes)
        .map_err(|source| DocsightError::Io {
            path: temporary.path().to_path_buf(),
            source,
        })?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|source| DocsightError::Io {
            path: temporary.path().to_path_buf(),
            source,
        })?;
    Ok(temporary)
}

fn backup_file(target: &Path, parent: &Path) -> Result<NamedTempFile, DocsightError> {
    let mut source = File::open(target).map_err(|source| DocsightError::Io {
        path: target.to_path_buf(),
        source,
    })?;
    let mut temporary = Builder::new()
        .prefix(".docsight-backup-")
        .tempfile_in(parent)
        .map_err(|source| DocsightError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    io::copy(&mut source, &mut temporary).map_err(|source| DocsightError::Io {
        path: target.to_path_buf(),
        source,
    })?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|source| DocsightError::Io {
            path: temporary.path().to_path_buf(),
            source,
        })?;
    Ok(temporary)
}

fn rollback_group(
    targets: &[PathBuf],
    mut backups: Vec<Option<NamedTempFile>>,
    published: usize,
    publish_error: DocsightError,
) -> DocsightError {
    for target in targets.iter().take(published).rev() {
        if let Err(error) = fs::remove_file(target)
            && error.kind() != io::ErrorKind::NotFound
        {
            return DocsightError::Io {
                path: target.clone(),
                source: io::Error::other(format!(
                    "artifact publish failed: {publish_error}; rollback failed: {error}"
                )),
            };
        }
    }
    for (target, backup) in targets.iter().zip(backups.drain(..published)) {
        if let Some(backup) = backup
            && let Err(error) = backup.persist(target)
        {
            return DocsightError::Io {
                path: target.clone(),
                source: io::Error::other(format!(
                    "artifact publish failed: {publish_error}; rollback failed: {}",
                    error.error
                )),
            };
        }
    }
    for backup in backups.into_iter().flatten() {
        let path = backup.path().to_path_buf();
        if let Err(error) = backup.close() {
            return DocsightError::Io {
                path,
                source: io::Error::other(format!(
                    "artifact publish failed: {publish_error}; backup cleanup failed: {error}"
                )),
            };
        }
    }
    publish_error
}

fn validate_member_name(name: &str) -> Result<(), DocsightError> {
    let path = Path::new(name);
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || path.file_name().and_then(|value| value.to_str()) != Some(name)
        || name == "."
        || name == ".."
    {
        return Err(invalid_artifact(format!(
            "artifact directory member must be a single file name: {name}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_publish_failure_restores_targets_and_removes_staging_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        fs::write(&first, b"old first")?;
        fs::write(&second, b"old second")?;

        let error = write_all_group_impl(
            &[
                (&first, b"new first".as_slice()),
                (&second, b"new second".as_slice()),
            ],
            Some(1),
        );

        assert!(matches!(error, Err(DocsightError::Io { .. })));
        assert_eq!(fs::read(&first)?, b"old first");
        assert_eq!(fs::read(&second)?, b"old second");
        let staging_files = fs::read_dir(directory.path())?
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".docsight-")
            })
            .count();
        assert_eq!(staging_files, 0);
        Ok(())
    }

    #[test]
    fn staged_group_publishes_only_requested_destinations_with_verified_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let stage = directory.path().join("stage");
        fs::create_dir(&stage)?;
        let first = directory.path().join("first.png");
        let second = directory.path().join("second.trace");

        let files = vec![
            stage_file_entry(&stage, &first, b"first bytes")?,
            stage_file_entry(&stage, &second, b"second bytes")?,
        ];
        append_manifest(&stage, StagedArtifact::Group { files })?;

        let allowed = vec![destination_text(&first)?, destination_text(&second)?];
        publish_staged_artifacts(&stage, &allowed)?;
        assert_eq!(fs::read(&first)?, b"first bytes");
        assert_eq!(fs::read(&second)?, b"second bytes");

        let rejected = directory.path().join("rejected.png");
        let file = stage_file_entry(&stage, &rejected, b"unrequested")?;
        append_manifest(&stage, StagedArtifact::File { file })?;
        let error = publish_staged_artifacts(&stage, &allowed);
        assert!(matches!(
            error,
            Err(DocsightError::VerificationFailed { .. })
        ));
        assert!(!rejected.exists());
        Ok(())
    }

    #[test]
    fn staged_directory_publishes_members_and_rejects_tampered_blob()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let stage = directory.path().join("stage");
        fs::create_dir(&stage)?;
        let target = directory.path().join("visual");
        let mut files = BTreeMap::new();
        files.insert("before.png".to_owned(), b"before".to_vec());
        files.insert("after.png".to_owned(), b"after".to_vec());
        stage_directory_entry(&stage, &target, &files)?;

        let allowed = vec![destination_text(&target)?];
        publish_staged_artifacts(&stage, &allowed)?;
        assert_eq!(fs::read(target.join("before.png"))?, b"before");
        assert_eq!(fs::read(target.join("after.png"))?, b"after");

        let blob_stage = directory.path().join("blob-stage");
        fs::create_dir(&blob_stage)?;
        let blob_target = directory.path().join("blob.png");
        let file = stage_file_entry(&blob_stage, &blob_target, b"original")?;
        fs::write(blob_stage.join(&file.staged), b"tampered")?;
        append_manifest(&blob_stage, StagedArtifact::File { file })?;
        let error = publish_staged_artifacts(&blob_stage, &[destination_text(&blob_target)?]);
        assert!(matches!(
            error,
            Err(DocsightError::VerificationFailed { .. })
        ));
        assert!(!blob_target.exists());
        Ok(())
    }
}
