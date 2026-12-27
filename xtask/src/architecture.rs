use crate::tooling::{
    common::*,
    process::{ProcessLimits, run_bounded},
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

fn prev_is_ident_continue(bytes: &[u8], index: usize) -> bool {
    index > 0 && is_ident_continue(bytes[index - 1])
}

fn raw_string_start(bytes: &[u8], index: usize) -> Option<(usize, usize)> {
    if prev_is_ident_continue(bytes, index) {
        return None;
    }
    let prefix = if bytes[index] == b'r' {
        1
    } else if (bytes[index] == b'b' || bytes[index] == b'c') && bytes.get(index + 1) == Some(&b'r')
    {
        2
    } else {
        return None;
    };
    let mut cursor = index.checked_add(prefix)?;
    let mut hashes = 0_usize;
    while bytes.get(cursor) == Some(&b'#') {
        hashes = hashes.checked_add(1)?;
        cursor = cursor.checked_add(1)?;
    }
    (bytes.get(cursor) == Some(&b'"')).then_some((cursor.checked_add(1)?, hashes))
}

fn normal_string_start(bytes: &[u8], index: usize) -> Option<usize> {
    if bytes[index] == b'"' {
        return index.checked_add(1);
    }
    if !prev_is_ident_continue(bytes, index)
        && (bytes[index] == b'b' || bytes[index] == b'c')
        && bytes.get(index + 1) == Some(&b'"')
    {
        return index.checked_add(2);
    }
    None
}

fn skip_raw_string(bytes: &[u8], mut index: usize, hashes: usize, line: &mut usize) -> usize {
    while index < bytes.len() {
        if bytes[index] == b'\n' {
            *line += 1;
            index += 1;
            continue;
        }
        if bytes[index] == b'"' {
            let matches_hashes = index
                .checked_add(1)
                .and_then(|start| {
                    start
                        .checked_add(hashes)
                        .and_then(|end| bytes.get(start..end))
                })
                .is_some_and(|slice| slice.iter().all(|byte| *byte == b'#'));
            if matches_hashes {
                return index.saturating_add(1).saturating_add(hashes);
            }
        }
        index += 1;
    }
    index
}

fn skip_normal_string(bytes: &[u8], mut index: usize, line: &mut usize) -> usize {
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => {
                index += 1;
                if index < bytes.len() {
                    if bytes[index] == b'\n' {
                        *line += 1;
                    }
                    index += 1;
                }
            }
            b'"' => return index + 1,
            b'\n' => {
                *line += 1;
                index += 1;
            }
            _ => index += 1,
        }
    }
    index
}

fn skip_char_or_lifetime(source: &str, bytes: &[u8], index: usize, line: &mut usize) -> usize {
    if bytes.get(index + 1) == Some(&b'\\') {
        let mut cursor = index + 2;
        while cursor < bytes.len() {
            match bytes[cursor] {
                b'\\' => {
                    cursor += 1;
                    if cursor < bytes.len() {
                        if bytes[cursor] == b'\n' {
                            *line += 1;
                        }
                        cursor += 1;
                    }
                }
                b'\'' => return cursor + 1,
                b'\n' => {
                    *line += 1;
                    return cursor + 1;
                }
                _ => cursor += 1,
            }
        }
        return cursor;
    }
    if let Some(ch) = source.get(index + 1..).and_then(|rest| rest.chars().next()) {
        let close = index + 1 + ch.len_utf8();
        if bytes.get(close) == Some(&b'\'') {
            if ch == '\n' {
                *line += 1;
            }
            return close + 1;
        }
    }
    index + 1
}

pub fn find_rust_comment_lines(source: &str) -> Vec<usize> {
    let bytes = source.as_bytes();
    let mut index = 0_usize;
    let mut line = 1_usize;
    let mut lines = Vec::new();
    while index < bytes.len() {
        if let Some((content_start, hashes)) = raw_string_start(bytes, index) {
            index = skip_raw_string(bytes, content_start, hashes, &mut line);
            continue;
        }
        if let Some(content_start) = normal_string_start(bytes, index) {
            index = skip_normal_string(bytes, content_start, &mut line);
            continue;
        }
        if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'/') {
            if lines.last() != Some(&line) {
                lines.push(line);
            }
            index += 2;
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'*') {
            if lines.last() != Some(&line) {
                lines.push(line);
            }
            let mut depth = 1_usize;
            index += 2;
            while index < bytes.len() && depth > 0 {
                if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'*') {
                    depth += 1;
                    index += 2;
                } else if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    depth -= 1;
                    index += 2;
                } else {
                    if bytes[index] == b'\n' {
                        line += 1;
                    }
                    index += 1;
                }
            }
            continue;
        }
        if bytes[index] == b'\'' {
            index = skip_char_or_lifetime(source, bytes, index, &mut line);
            continue;
        }
        if bytes[index] == b'\n' {
            line += 1;
        }
        index += 1;
    }
    lines
}

pub fn audit(root: &Path) -> Result<Value> {
    let result = run_bounded(
        &[
            "git",
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
        root,
        &ProcessLimits {
            output_bytes: 4_194_304,
            ..ProcessLimits::default()
        },
        None,
    )?;
    require(
        result.returncode == 0 && result.termination.is_none(),
        "GIT_STATE_UNAVAILABLE",
        "Cannot enumerate project files",
    )?;
    let deleted_result = run_bounded(
        &["git", "ls-files", "--deleted", "-z"],
        root,
        &ProcessLimits {
            output_bytes: 4_194_304,
            ..ProcessLimits::default()
        },
        None,
    )?;
    require(
        deleted_result.returncode == 0 && deleted_result.termination.is_none(),
        "GIT_STATE_UNAVAILABLE",
        "Cannot enumerate deleted project files",
    )?;
    let deleted: BTreeSet<&str> = deleted_result
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(text)
        .collect::<Result<_>>()?;
    let mut violations = Vec::new();
    let mut count = 0;
    for raw in result
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = text(raw)?;
        safe_member(name)?;
        if deleted.contains(name) {
            continue;
        }
        count += 1;
        let lower_name = name.to_ascii_lowercase();
        let foreign_source = [".py", ".pyc", ".pyw", ".js", ".ts", ".go"]
            .iter()
            .any(|extension| lower_name.ends_with(extension));
        let is_rust_file = lower_name.ends_with(".rs");
        let is_text_file = is_rust_file
            || [
                ".json",
                ".toml",
                ".md",
                ".yml",
                ".yaml",
                ".lock",
                ".gitignore",
                ".gitattributes",
            ]
            .iter()
            .any(|extension| lower_name.ends_with(extension))
            || lower_name.starts_with("license");
        if is_text_file {
            let bytes = read_bytes(&contained_file(root, name)?, MAX_FILE_BYTES)?;
            if bytes.contains(&b'\r') {
                violations.push(format!("{name} (contains CRLF line endings)"));
            }
            if is_rust_file {
                for line in find_rust_comment_lines(text(&bytes)?) {
                    violations.push(format!("{name}:{line} (contains Rust comment)"));
                }
            }
        }
        if foreign_source || lower_name.split('/').any(|part| part == "__pycache__") {
            violations.push(name.to_owned());
        } else if name.starts_with(".github/workflows/")
            || name.ends_with("Cargo.toml")
            || lower_name.ends_with(".md")
        {
            let bytes = read_bytes(&contained_file(root, name)?, MAX_JSON_BYTES)?;
            let content = text(&bytes)?.to_ascii_lowercase();
            let configuration = !lower_name.ends_with(".md");
            let runtime = configuration
                && ["python", "pip ", "pip3 ", "pyo3"]
                    .iter()
                    .any(|needle| content.contains(needle));
            let command = [
                "python -",
                "python3 -",
                "python scripts/",
                "python3 scripts/",
                "pip install",
                "pip3 install",
            ]
            .iter()
            .any(|needle| content.contains(needle));
            if runtime || command {
                violations.push(name.to_owned());
            }
        }
    }
    violations.sort();
    violations.dedup();
    Ok(json!({
        "schema": "docsight.architecture-check/v1",
        "rust_only": violations.is_empty(),
        "files_checked": count,
        "violations": violations,
    }))
}
