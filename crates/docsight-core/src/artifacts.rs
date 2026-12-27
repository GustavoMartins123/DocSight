use crate::DocsightError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use tempfile::{Builder, NamedTempFile};

pub const SANDBOX_ARTIFACT_STAGE_ENV: &str = "DOCSIGHT_SANDBOX_ARTIFACT_STAGE";
const STAGE_MANIFEST_FILE: &str = "manifest.ndjson";
const STREAM_COPY_BUFFER_BYTES: usize = 64 * 1024;
#[cfg(target_os = "windows")]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
#[cfg(target_os = "windows")]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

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
        validate_output_parent(output)?;
        let target = prospective_output_path(output)?;
        match fs::symlink_metadata(output) {
            Ok(metadata) if is_symlink_or_reparse(&metadata) => {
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
    validate_output_parent(path)?;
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
            let metadata = fs::symlink_metadata(parent).map_err(|source| DocsightError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
            reject_symlink_or_reparse(parent, &metadata)?;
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

pub fn write_file_atomic<F, T>(path: &Path, write_fn: F) -> Result<T, DocsightError>
where
    F: FnOnce(&mut File) -> Result<T, DocsightError>,
{
    if let Some(stage) = staging_directory() {
        let destination = destination_text(path)?;
        let mut temporary = Builder::new()
            .prefix("artifact-")
            .tempfile_in(&stage)
            .map_err(|source| DocsightError::Io {
                path: stage.clone(),
                source,
            })?;
        let result = write_fn(temporary.as_file_mut())?;
        temporary
            .as_file()
            .sync_all()
            .map_err(|source| DocsightError::Io {
                path: temporary.path().to_path_buf(),
                source,
            })?;
        let temp_path = temporary.path().to_path_buf();
        let (sha256, len) = stream_file_sha256(temporary.as_file_mut(), &temp_path)?;
        let staged_path = temporary
            .keep()
            .map_err(|error| DocsightError::Io {
                path: stage.clone(),
                source: error.error,
            })?
            .1;
        let staged = staged_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid_artifact("staged artifact has no name".to_owned()))?
            .to_owned();
        append_manifest(
            &stage,
            StagedArtifact::File {
                file: StagedFile {
                    destination,
                    staged,
                    sha256,
                    bytes: len,
                },
            },
        )?;
        return Ok(result);
    }
    validate_artifact_paths(&[], &[path])?;
    let target = prospective_output_path(path)?;
    let parent = target
        .parent()
        .ok_or_else(|| invalid_artifact("artifact output has no parent directory".to_owned()))?;
    let mut temporary = Builder::new()
        .prefix(".docsight-stage-")
        .tempfile_in(parent)
        .map_err(|source| DocsightError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    let result = write_fn(temporary.as_file_mut())?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|source| DocsightError::Io {
            path: temporary.path().to_path_buf(),
            source,
        })?;
    persist_verified_file(path, &target, temporary)?;
    Ok(result)
}

fn stream_file_sha256(file: &mut File, path: &Path) -> Result<(String, u64), DocsightError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut buffer = vec![0_u8; STREAM_COPY_BUFFER_BYTES];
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
        let read_u64 = u64::try_from(read).map_err(|_| {
            invalid_artifact(
                "staged artifact byte length is outside the supported range".to_owned(),
            )
        })?;
        total = total.checked_add(read_u64).ok_or_else(|| {
            invalid_artifact(
                "staged artifact byte length is outside the supported range".to_owned(),
            )
        })?;
        hasher.update(&buffer[..read]);
    }
    Ok((format_hex(&hasher.finalize()), total))
}

fn publish_file(path: &Path, bytes: &[u8]) -> Result<(), DocsightError> {
    validate_artifact_paths(&[], &[path])?;
    let target = prospective_output_path(path)?;
    let parent = target
        .parent()
        .ok_or_else(|| invalid_artifact("artifact output has no parent directory".to_owned()))?;
    let temporary = stage_file(parent, bytes)?;
    persist_verified_file(path, &target, temporary)
}

fn persist_verified_file(
    path: &Path,
    target: &Path,
    temporary: NamedTempFile,
) -> Result<(), DocsightError> {
    validate_output_parent(path)?;
    verify_target_slot(target)?;
    temporary
        .persist(target)
        .map_err(|error| DocsightError::Io {
            path: target.to_path_buf(),
            source: error.error,
        })?;
    Ok(())
}

pub fn anonymous_temp_file() -> Result<File, DocsightError> {
    tempfile::tempfile().map_err(|source| DocsightError::Io {
        path: PathBuf::from("<temp-file>"),
        source,
    })
}

pub fn write_file_group_atomic(entries: Vec<(&Path, NamedTempFile)>) -> Result<(), DocsightError> {
    let stage = staging_directory();
    write_file_group_atomic_in(entries, stage.as_deref(), None)
}

fn write_file_group_atomic_in(
    entries: Vec<(&Path, NamedTempFile)>,
    stage: Option<&Path>,
    fail_publish_at: Option<usize>,
) -> Result<(), DocsightError> {
    if entries.is_empty() {
        return Ok(());
    }
    if let Some(stage) = stage {
        let mut files = Vec::with_capacity(entries.len());
        for (path, temp) in entries {
            files.push(stage_tempfile_entry(stage, path, temp)?);
        }
        return append_manifest(stage, StagedArtifact::Group { files });
    }
    let outputs = entries.iter().map(|(path, _)| *path).collect::<Vec<_>>();
    validate_artifact_paths(&[], &outputs)?;

    let mut staged = Vec::with_capacity(entries.len());
    let mut targets = Vec::with_capacity(entries.len());
    let mut originals = Vec::with_capacity(entries.len());
    for (path, temp) in entries {
        let target = prospective_output_path(path)?;
        let parent = target.parent().ok_or_else(|| {
            invalid_artifact("artifact output has no parent directory".to_owned())
        })?;
        staged.push(prepare_tempfile_in_parent(parent, temp)?);
        targets.push(target);
        originals.push(path.to_path_buf());
    }

    publish_staged_group(originals, targets, staged, fail_publish_at)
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
    let mut originals = Vec::with_capacity(entries.len());
    for (path, bytes) in entries {
        let target = prospective_output_path(path)?;
        let parent = target.parent().ok_or_else(|| {
            invalid_artifact("artifact output has no parent directory".to_owned())
        })?;
        staged.push(stage_file(parent, bytes)?);
        targets.push(target);
        originals.push((*path).to_path_buf());
    }

    publish_staged_group(originals, targets, staged, fail_publish_at)
}

fn publish_staged_group(
    originals: Vec<PathBuf>,
    targets: Vec<PathBuf>,
    staged: Vec<NamedTempFile>,
    fail_publish_at: Option<usize>,
) -> Result<(), DocsightError> {
    for original in &originals {
        validate_output_parent(original)?;
    }

    let mut backups = Vec::with_capacity(targets.len());
    for target in &targets {
        let parent = target.parent().ok_or_else(|| {
            invalid_artifact("artifact output has no parent directory".to_owned())
        })?;
        backups.push(backup_file_if_present(target, parent)?);
    }

    let mut published = 0_usize;
    for (index, ((original, target), temporary)) in
        originals.iter().zip(targets.iter()).zip(staged).enumerate()
    {
        if fail_publish_at == Some(index) {
            let publish_error = DocsightError::Io {
                path: target.clone(),
                source: io::Error::other("injected artifact publication failure"),
            };
            return Err(rollback_group(&targets, backups, published, publish_error));
        }
        if let Err(validation_error) =
            validate_output_parent(original).and_then(|()| verify_target_slot(target))
        {
            return Err(rollback_group(
                &targets,
                backups,
                published,
                validation_error,
            ));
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

pub fn write_directory_atomic_with<F, T>(path: &Path, write_fn: F) -> Result<T, DocsightError>
where
    F: FnOnce(&Path) -> Result<(T, Vec<String>), DocsightError>,
{
    if let Some(stage) = staging_directory() {
        let destination = destination_text(path)?;
        let staging = Builder::new()
            .prefix("dir-")
            .tempdir_in(&stage)
            .map_err(|source| DocsightError::Io {
                path: stage.clone(),
                source,
            })?;
        let (value, members) = write_fn(staging.path())?;
        for name in &members {
            validate_member_name(name)?;
        }
        let staging_path = staging.keep();
        let staged = staging_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid_artifact("staged directory has no name".to_owned()))?
            .to_owned();
        append_manifest(
            &stage,
            StagedArtifact::Directory {
                destination,
                staged,
                members,
            },
        )?;
        return Ok(value);
    }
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
    let (value, members) = write_fn(staging.path())?;
    for name in &members {
        validate_member_name(name)?;
    }
    let staging_path = staging.keep();
    if let Err(error) = validate_output_parent(path) {
        return Err(cleanup_staged_directory(staging_path, error));
    }
    if let Err(source) = fs::symlink_metadata(&target) {
        if source.kind() != io::ErrorKind::NotFound {
            return Err(cleanup_staged_directory(
                staging_path,
                DocsightError::Io {
                    path: target,
                    source,
                },
            ));
        }
    } else {
        return Err(cleanup_staged_directory(
            staging_path,
            invalid_artifact(format!(
                "artifact output directory already exists: {}",
                target.display()
            )),
        ));
    }
    if let Err(source) = fs::rename(&staging_path, &target) {
        return Err(cleanup_staged_directory(
            staging_path,
            DocsightError::Io {
                path: target,
                source,
            },
        ));
    }
    Ok(value)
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
    for_each_manifest_entry(stage, |entry| match entry {
        StagedArtifact::File { file } => {
            ensure_allowed_destination(&file.destination, allowed)?;
            let destination = Path::new(&file.destination);
            validate_artifact_paths(&[], &[destination])?;
            let target = prospective_output_path(destination)?;
            let parent = target.parent().ok_or_else(|| {
                invalid_artifact("artifact output has no parent directory".to_owned())
            })?;
            let temporary = stream_and_verify_staged_file(stage, &file, parent)?;
            persist_verified_file(destination, &target, temporary)
        }
        StagedArtifact::Group { files } => {
            if files.is_empty() {
                return Ok(());
            }
            let originals = files
                .iter()
                .map(|file| PathBuf::from(&file.destination))
                .collect::<Vec<_>>();
            for file in &files {
                ensure_allowed_destination(&file.destination, allowed)?;
            }
            let output_refs = originals.iter().map(PathBuf::as_path).collect::<Vec<_>>();
            validate_artifact_paths(&[], &output_refs)?;

            let mut targets = Vec::with_capacity(files.len());
            let mut staged = Vec::with_capacity(files.len());
            for (original, file) in originals.iter().zip(&files) {
                let target = prospective_output_path(original)?;
                let parent = target.parent().ok_or_else(|| {
                    invalid_artifact("artifact output has no parent directory".to_owned())
                })?;
                staged.push(stream_and_verify_staged_file(stage, file, parent)?);
                targets.push(target);
            }
            publish_staged_group(originals, targets, staged, None)
        }
        StagedArtifact::Directory {
            destination,
            staged,
            members,
        } => {
            ensure_allowed_destination(&destination, allowed)?;
            validate_member_name(&staged)?;
            let destination_path = Path::new(&destination);
            publish_staged_directory(stage, &staged, &members, destination_path)
        }
    })
}

fn publish_staged_directory(
    stage: &Path,
    staged: &str,
    members: &[String],
    destination: &Path,
) -> Result<(), DocsightError> {
    validate_new_artifact_directory(destination)?;
    let source_dir = stage.join(staged);
    let source_meta = fs::symlink_metadata(&source_dir).map_err(|source| DocsightError::Io {
        path: source_dir.clone(),
        source,
    })?;
    reject_symlink_or_reparse(&source_dir, &source_meta)?;
    if !source_meta.is_dir() {
        return Err(DocsightError::VerificationFailed {
            message: format!("staged artifact directory is invalid: {staged}"),
        });
    }
    let target = prospective_output_path(destination)?;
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
    let mut buffer = vec![0_u8; STREAM_COPY_BUFFER_BYTES];
    for name in members {
        validate_member_name(name)?;
        let source_path = source_dir.join(name);
        let mut source = open_regular_nofollow(&source_path)?;
        let member_destination = staging.path().join(name);
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&member_destination)
            .map_err(|source| DocsightError::Io {
                path: member_destination.clone(),
                source,
            })?;
        copy_with_buffer(
            &mut source,
            &mut output,
            &mut buffer,
            &source_path,
            &member_destination,
        )?;
        output.sync_all().map_err(|source| DocsightError::Io {
            path: member_destination,
            source,
        })?;
    }

    let staging_path = staging.keep();
    if let Err(error) = validate_output_parent(destination) {
        return Err(cleanup_staged_directory(staging_path, error));
    }
    if let Err(source) = fs::symlink_metadata(&target) {
        if source.kind() != io::ErrorKind::NotFound {
            return Err(cleanup_staged_directory(
                staging_path,
                DocsightError::Io {
                    path: target,
                    source,
                },
            ));
        }
    } else {
        return Err(cleanup_staged_directory(
            staging_path,
            invalid_artifact(format!(
                "artifact output directory already exists: {}",
                target.display()
            )),
        ));
    }
    if let Err(source) = fs::rename(&staging_path, &target) {
        return Err(cleanup_staged_directory(
            staging_path,
            DocsightError::Io {
                path: target,
                source,
            },
        ));
    }
    Ok(())
}

fn cleanup_staged_directory(staging_path: PathBuf, error: DocsightError) -> DocsightError {
    match fs::remove_dir_all(&staging_path) {
        Ok(()) => error,
        Err(cleanup_error) => DocsightError::Io {
            path: staging_path,
            source: io::Error::other(format!("{error}; staging cleanup failed: {cleanup_error}")),
        },
    }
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

fn stage_tempfile_entry(
    stage: &Path,
    destination: &Path,
    mut temp: NamedTempFile,
) -> Result<StagedFile, DocsightError> {
    let destination = destination_text(destination)?;
    let same_dir = is_same_parent_dir(temp.path(), stage)?;
    let (staged_path, sha256, len) = if same_dir {
        temp.as_file()
            .sync_all()
            .map_err(|source| DocsightError::Io {
                path: temp.path().to_path_buf(),
                source,
            })?;
        let temp_path = temp.path().to_path_buf();
        let (sha256, len) = stream_file_sha256(temp.as_file_mut(), &temp_path)?;
        let staged_path = temp
            .keep()
            .map_err(|error| DocsightError::Io {
                path: stage.to_path_buf(),
                source: error.error,
            })?
            .1;
        (staged_path, sha256, len)
    } else {
        let mut staged = Builder::new()
            .prefix("artifact-")
            .tempfile_in(stage)
            .map_err(|source| DocsightError::Io {
                path: stage.to_path_buf(),
                source,
            })?;
        let temp_path = temp.path().to_path_buf();
        let staged_file_path = staged.path().to_path_buf();
        let (sha256, len) = copy_and_hash_file(
            temp.as_file_mut(),
            staged.as_file_mut(),
            &temp_path,
            &staged_file_path,
        )?;
        staged
            .as_file()
            .sync_all()
            .map_err(|source| DocsightError::Io {
                path: staged.path().to_path_buf(),
                source,
            })?;
        let staged_path = staged
            .keep()
            .map_err(|error| DocsightError::Io {
                path: stage.to_path_buf(),
                source: error.error,
            })?
            .1;
        (staged_path, sha256, len)
    };
    let staged = staged_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid_artifact("staged artifact has no name".to_owned()))?
        .to_owned();
    Ok(StagedFile {
        destination,
        staged,
        sha256,
        bytes: len,
    })
}

fn prepare_tempfile_in_parent(
    parent: &Path,
    mut temp: NamedTempFile,
) -> Result<NamedTempFile, DocsightError> {
    if is_same_parent_dir(temp.path(), parent)? {
        temp.as_file()
            .sync_all()
            .map_err(|source| DocsightError::Io {
                path: temp.path().to_path_buf(),
                source,
            })?;
        return Ok(temp);
    }
    let mut staged = Builder::new()
        .prefix(".docsight-stage-")
        .tempfile_in(parent)
        .map_err(|source| DocsightError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    let source_path = temp.path().to_path_buf();
    let dest_path = staged.path().to_path_buf();
    temp.as_file_mut()
        .seek(SeekFrom::Start(0))
        .map_err(|source| DocsightError::Io {
            path: source_path.clone(),
            source,
        })?;
    let mut buffer = vec![0_u8; STREAM_COPY_BUFFER_BYTES];
    copy_with_buffer(
        temp.as_file_mut(),
        staged.as_file_mut(),
        &mut buffer,
        &source_path,
        &dest_path,
    )?;
    staged
        .as_file()
        .sync_all()
        .map_err(|source| DocsightError::Io {
            path: dest_path,
            source,
        })?;
    Ok(staged)
}

fn is_same_parent_dir(file_path: &Path, target_dir: &Path) -> Result<bool, DocsightError> {
    let Some(parent) = file_path.parent() else {
        return Ok(false);
    };
    same_file::is_same_file(parent, target_dir).map_err(|source| DocsightError::Io {
        path: parent.to_path_buf(),
        source,
    })
}

fn copy_and_hash_file(
    source: &mut File,
    destination: &mut File,
    source_path: &Path,
    destination_path: &Path,
) -> Result<(String, u64), DocsightError> {
    source
        .seek(SeekFrom::Start(0))
        .map_err(|source| DocsightError::Io {
            path: source_path.to_path_buf(),
            source,
        })?;
    let mut buffer = vec![0_u8; STREAM_COPY_BUFFER_BYTES];
    let mut hasher = Sha256::new();
    let mut total = 0_u64;
    loop {
        let read = match source.read(&mut buffer) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(DocsightError::Io {
                    path: source_path.to_path_buf(),
                    source: error,
                });
            }
        };
        if read == 0 {
            break;
        }
        let read_u64 = u64::try_from(read).map_err(|_| {
            invalid_artifact(
                "staged artifact byte length is outside the supported range".to_owned(),
            )
        })?;
        total = total.checked_add(read_u64).ok_or_else(|| {
            invalid_artifact(
                "staged artifact byte length is outside the supported range".to_owned(),
            )
        })?;
        hasher.update(&buffer[..read]);
        destination
            .write_all(&buffer[..read])
            .map_err(|error| DocsightError::Io {
                path: destination_path.to_path_buf(),
                source: error,
            })?;
    }
    Ok((format_hex(&hasher.finalize()), total))
}

fn append_manifest(stage: &Path, entry: StagedArtifact) -> Result<(), DocsightError> {
    let mut line = serde_json::to_vec(&entry).map_err(|error| DocsightError::BackendFailure {
        backend: "docsight-artifacts".to_owned(),
        message: error.to_string(),
    })?;
    line.push(b'\n');
    let manifest = stage.join(STAGE_MANIFEST_FILE);
    let mut file = open_manifest_append(&manifest)?;
    file.write_all(&line).map_err(|source| DocsightError::Io {
        path: manifest.clone(),
        source,
    })?;
    file.sync_all().map_err(|source| DocsightError::Io {
        path: manifest,
        source,
    })?;
    Ok(())
}

fn open_manifest_append(path: &Path) -> Result<File, DocsightError> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(invalid_artifact(format!(
                "sandbox artifact manifest must not be a symbolic link: {}",
                path.display()
            )));
        }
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
    reject_symlink_or_reparse(path, &metadata)?;
    if !metadata.is_file() {
        return Err(invalid_artifact(format!(
            "sandbox artifact manifest must be a regular file: {}",
            path.display()
        )));
    }
    Ok(file)
}

fn for_each_manifest_entry<F>(stage: &Path, mut handle: F) -> Result<(), DocsightError>
where
    F: FnMut(StagedArtifact) -> Result<(), DocsightError>,
{
    let manifest = stage.join(STAGE_MANIFEST_FILE);
    let file = match open_regular_nofollow_optional(&manifest)? {
        Some(file) => file,
        None => return Ok(()),
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|source| DocsightError::Io {
                path: manifest.clone(),
                source,
            })?;
        if read == 0 {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let entry: StagedArtifact =
            serde_json::from_str(&line).map_err(|error| DocsightError::VerificationFailed {
                message: format!("sandbox artifact manifest is invalid: {error}"),
            })?;
        handle(entry)?;
    }
    Ok(())
}

fn stream_and_verify_staged_file(
    stage: &Path,
    file: &StagedFile,
    parent: &Path,
) -> Result<NamedTempFile, DocsightError> {
    validate_member_name(&file.staged)?;
    let path = stage.join(&file.staged);
    let mut source = open_regular_nofollow(&path)?;
    let mut temporary = Builder::new()
        .prefix(".docsight-stage-")
        .tempfile_in(parent)
        .map_err(|source| DocsightError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    let mut buffer = vec![0_u8; STREAM_COPY_BUFFER_BYTES];
    let mut hasher = Sha256::new();
    let mut copied = 0_u64;
    loop {
        let read = match source.read(&mut buffer) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(source) => return Err(DocsightError::Io { path, source }),
        };
        if read == 0 {
            break;
        }
        let read_u64 = u64::try_from(read).map_err(|_| {
            invalid_artifact(
                "staged artifact byte length is outside the supported range".to_owned(),
            )
        })?;
        copied = copied.checked_add(read_u64).ok_or_else(|| {
            invalid_artifact(
                "staged artifact byte length is outside the supported range".to_owned(),
            )
        })?;
        if copied > file.bytes {
            return Err(DocsightError::VerificationFailed {
                message: format!(
                    "staged artifact failed integrity verification: {}",
                    file.destination
                ),
            });
        }
        hasher.update(&buffer[..read]);
        temporary
            .write_all(&buffer[..read])
            .map_err(|source| DocsightError::Io {
                path: temporary.path().to_path_buf(),
                source,
            })?;
    }
    let digest = format_hex(&hasher.finalize());
    if copied != file.bytes || digest != file.sha256 {
        return Err(DocsightError::VerificationFailed {
            message: format!(
                "staged artifact failed integrity verification: {}",
                file.destination
            ),
        });
    }
    temporary
        .as_file()
        .sync_all()
        .map_err(|source| DocsightError::Io {
            path: temporary.path().to_path_buf(),
            source,
        })?;
    Ok(temporary)
}

fn copy_with_buffer(
    source: &mut File,
    destination: &mut File,
    buffer: &mut [u8],
    source_path: &Path,
    destination_path: &Path,
) -> Result<(), DocsightError> {
    loop {
        let read = match source.read(buffer) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(DocsightError::Io {
                    path: source_path.to_path_buf(),
                    source: error,
                });
            }
        };
        if read == 0 {
            return Ok(());
        }
        destination
            .write_all(&buffer[..read])
            .map_err(|error| DocsightError::Io {
                path: destination_path.to_path_buf(),
                source: error,
            })?;
    }
}

fn format_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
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
    validate_parent_components(parent)?;
    let parent = fs::canonicalize(parent).map_err(|source| DocsightError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let metadata = fs::symlink_metadata(&parent).map_err(|source| DocsightError::Io {
        path: parent.clone(),
        source,
    })?;
    reject_symlink_or_reparse(&parent, &metadata)?;
    if !metadata.is_dir() {
        return Err(invalid_artifact(format!(
            "artifact output parent is not a directory: {}",
            parent.display()
        )));
    }
    Ok(parent.join(name))
}

fn validate_output_parent(path: &Path) -> Result<(), DocsightError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    validate_parent_components(parent)
}

fn validate_parent_components(parent: &Path) -> Result<(), DocsightError> {
    let absolute = if parent.is_absolute() {
        parent.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| DocsightError::Io {
                path: parent.to_path_buf(),
                source,
            })?
            .join(parent)
    };
    let mut current = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {
                current.push(component.as_os_str());
            }
            Component::ParentDir | Component::Normal(_) => {
                current.push(component.as_os_str());
                if is_platform_root_alias(&current) {
                    continue;
                }
                match fs::symlink_metadata(&current) {
                    Ok(metadata) => reject_symlink_or_reparse(&current, &metadata)?,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(source) => {
                        return Err(DocsightError::Io {
                            path: current,
                            source,
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn is_platform_root_alias(path: &Path) -> bool {
    matches!(path.to_str(), Some("/var") | Some("/tmp") | Some("/etc"))
}

#[cfg(not(target_os = "macos"))]
fn is_platform_root_alias(_path: &Path) -> bool {
    false
}

fn is_symlink_or_reparse(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

fn reject_symlink_or_reparse(path: &Path, metadata: &fs::Metadata) -> Result<(), DocsightError> {
    if is_symlink_or_reparse(metadata) {
        return Err(invalid_artifact(format!(
            "artifact path must not traverse or target a symbolic link: {}",
            path.display()
        )));
    }
    Ok(())
}

fn verify_target_slot(target: &Path) -> Result<(), DocsightError> {
    let Some(file) = open_regular_nofollow_optional(target)? else {
        return Ok(());
    };
    let metadata = file.metadata().map_err(|source| DocsightError::Io {
        path: target.to_path_buf(),
        source,
    })?;
    if metadata.permissions().readonly() {
        return Err(invalid_artifact(format!(
            "artifact output is read-only: {}",
            target.display()
        )));
    }
    Ok(())
}

fn open_regular_nofollow(path: &Path) -> Result<File, DocsightError> {
    open_regular_nofollow_optional(path)?.ok_or_else(|| DocsightError::Io {
        path: path.to_path_buf(),
        source: io::Error::from(io::ErrorKind::NotFound),
    })
}

fn open_regular_nofollow_optional(path: &Path) -> Result<Option<File>, DocsightError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(invalid_artifact(format!(
                "artifact output must not be a symbolic link: {}",
                path.display()
            )));
        }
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
    reject_symlink_or_reparse(path, &metadata)?;
    if !metadata.is_file() {
        return Err(invalid_artifact(format!(
            "artifact output must be a regular file: {}",
            path.display()
        )));
    }
    Ok(Some(file))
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

fn backup_file_if_present(
    target: &Path,
    parent: &Path,
) -> Result<Option<NamedTempFile>, DocsightError> {
    let Some(mut source) = open_regular_nofollow_optional(target)? else {
        return Ok(None);
    };
    let metadata = source.metadata().map_err(|source| DocsightError::Io {
        path: target.to_path_buf(),
        source,
    })?;
    if metadata.permissions().readonly() {
        return Err(invalid_artifact(format!(
            "artifact output is read-only: {}",
            target.display()
        )));
    }
    let mut temporary = Builder::new()
        .prefix(".docsight-backup-")
        .tempfile_in(parent)
        .map_err(|source| DocsightError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    let mut buffer = vec![0_u8; STREAM_COPY_BUFFER_BYTES];
    let backup_path = temporary.path().to_path_buf();
    copy_with_buffer(
        &mut source,
        temporary.as_file_mut(),
        &mut buffer,
        target,
        &backup_path,
    )?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|source| DocsightError::Io {
            path: temporary.path().to_path_buf(),
            source,
        })?;
    Ok(Some(temporary))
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

    #[test]
    fn publish_file_overwrites_existing_regular_file() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let target = directory.path().join("output.png");
        publish_file(&target, b"first version")?;
        publish_file(&target, b"second version")?;
        assert_eq!(fs::read(&target)?, b"second version");
        Ok(())
    }

    #[test]
    fn streaming_staged_publish_handles_multi_megabyte_file_and_rejects_oversized_blob()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let stage = directory.path().join("stage");
        fs::create_dir(&stage)?;
        let target = directory.path().join("large.bin");
        let payload_len = 3 * 1024 * 1024 + 137;
        let payload: Vec<u8> = (0..payload_len)
            .map(|index| u8::try_from(index % 251).unwrap_or(0))
            .collect();
        let entry = stage_file_entry(&stage, &target, &payload)?;
        append_manifest(&stage, StagedArtifact::File { file: entry })?;
        let allowed = vec![destination_text(&target)?];
        publish_staged_artifacts(&stage, &allowed)?;
        assert_eq!(fs::metadata(&target)?.len(), payload_len as u64);
        assert_eq!(
            crate::sha256_hex(&fs::read(&target)?),
            crate::sha256_hex(&payload)
        );

        let oversized_stage = directory.path().join("oversized-stage");
        fs::create_dir(&oversized_stage)?;
        let oversized_target = directory.path().join("oversized.bin");
        let mut oversized = stage_file_entry(&oversized_stage, &oversized_target, b"short")?;
        oversized.bytes = 4;
        append_manifest(&oversized_stage, StagedArtifact::File { file: oversized })?;
        let error =
            publish_staged_artifacts(&oversized_stage, &[destination_text(&oversized_target)?]);
        assert!(matches!(
            error,
            Err(DocsightError::VerificationFailed { .. })
        ));
        assert!(!oversized_target.exists());
        Ok(())
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn publish_file_rejects_junction_parent() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let real_dir = directory.path().join("real");
        let link_dir = directory.path().join("junction");
        fs::create_dir(&real_dir)?;
        let status = std::process::Command::new("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                link_dir.to_str().ok_or("junction path")?,
                real_dir.to_str().ok_or("real path")?,
            ])
            .status()?;
        assert!(status.success());
        let result = publish_file(&link_dir.join("out.png"), b"payload");
        let _ = fs::remove_dir(&link_dir);
        assert!(matches!(result, Err(DocsightError::InvalidArgument { .. })));
        assert!(!real_dir.join("out.png").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn publish_file_rejects_symlink_target_and_symlink_parent()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir()?;
        let real_dir = directory.path().join("real");
        fs::create_dir(&real_dir)?;
        let real_file = real_dir.join("target.bin");
        fs::write(&real_file, b"keep")?;

        let link_file = directory.path().join("link.bin");
        symlink(&real_file, &link_file)?;
        assert!(matches!(
            publish_file(&link_file, b"overwrite"),
            Err(DocsightError::InvalidArgument { .. })
        ));
        assert_eq!(fs::read(&real_file)?, b"keep");

        let link_dir = directory.path().join("link-dir");
        symlink(&real_dir, &link_dir)?;
        assert!(matches!(
            publish_file(&link_dir.join("child.bin"), b"overwrite"),
            Err(DocsightError::InvalidArgument { .. })
        ));
        assert!(!real_dir.join("child.bin").exists());
        Ok(())
    }

    #[test]
    fn ndjson_manifest_over_one_megabyte_streams_and_publishes()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let stage = directory.path().join("stage");
        fs::create_dir(&stage)?;
        let payload = b"ok";
        let target_file = directory.path().join("short.bin");
        let entry = stage_file_entry(&stage, &target_file, payload)?;
        let manifest_path = stage.join(STAGE_MANIFEST_FILE);
        let mut manifest = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&manifest_path)?;
        let line = serde_json::to_string(&StagedArtifact::File { file: entry })?;
        let mut written = 0_u64;
        while written <= 1_048_576 {
            writeln!(manifest, "{line}")?;
            written = written.saturating_add(line.len() as u64 + 1);
        }
        manifest.sync_all()?;
        drop(manifest);

        assert!(fs::metadata(&manifest_path)?.len() > 1_048_576);
        publish_staged_artifacts(&stage, &[destination_text(&target_file)?])?;
        assert_eq!(fs::read(&target_file)?, payload);
        Ok(())
    }

    #[test]
    fn write_file_group_atomic_rolls_back_and_stages_single_group_entry()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let first = directory.path().join("first.png");
        let second = directory.path().join("second.trace");
        fs::write(&first, b"orig-1")?;
        fs::write(&second, b"orig-2")?;

        let mut temp_first = Builder::new().tempfile_in(directory.path())?;
        temp_first.write_all(b"new-1")?;
        let mut temp_second = Builder::new().tempfile_in(directory.path())?;
        temp_second.write_all(b"new-2")?;

        let error = write_file_group_atomic_in(
            vec![(&first, temp_first), (&second, temp_second)],
            None,
            Some(1),
        );
        assert!(matches!(error, Err(DocsightError::Io { .. })));
        assert_eq!(fs::read(&first)?, b"orig-1");
        assert_eq!(fs::read(&second)?, b"orig-2");
        let leftover = fs::read_dir(directory.path())?
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".docsight-")
            })
            .count();
        assert_eq!(leftover, 0);

        let stage = directory.path().join("stage");
        fs::create_dir(&stage)?;
        let out_first = directory.path().join("staged-first.png");
        let out_second = directory.path().join("staged-second.trace");
        let mut staged_first = Builder::new().tempfile_in(&stage)?;
        staged_first.write_all(b"staged-1")?;
        let mut staged_second = Builder::new().tempfile_in(&stage)?;
        staged_second.write_all(b"staged-2")?;
        write_file_group_atomic_in(
            vec![(&out_first, staged_first), (&out_second, staged_second)],
            Some(&stage),
            None,
        )?;
        let manifest_text = fs::read_to_string(stage.join(STAGE_MANIFEST_FILE))?;
        let lines: Vec<&str> = manifest_text.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\"kind\":\"group\""));
        publish_staged_artifacts(
            &stage,
            &[
                destination_text(&out_first)?,
                destination_text(&out_second)?,
            ],
        )?;
        assert_eq!(fs::read(&out_first)?, b"staged-1");
        assert_eq!(fs::read(&out_second)?, b"staged-2");
        Ok(())
    }
}
