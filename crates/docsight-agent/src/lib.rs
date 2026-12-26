use docsight_core::{
    Diagnostic, DocsightError, DocumentSource, ErrorLocation, FxHashMap, FxHasher,
};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::hash::Hasher;
use std::io::{BufWriter, Write};
use std::path::PathBuf;

pub const AGENT_SCHEMA: &str = "docsight.agent/v2";
const NDJSON_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CountingWriter {
    pub bytes: usize,
}

impl CountingWriter {
    pub fn new() -> Self {
        Self { bytes: 0 }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.checked_add(buf.len()).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "byte count overflow")
        })?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub fn serialized_json_len<T: Serialize>(value: &T) -> Result<usize, DocsightError> {
    let mut counter = CountingWriter::new();
    serde_json::to_writer(&mut counter, value).map_err(|error| {
        DocsightError::MalformedDocument {
            message: error.to_string(),
        }
    })?;
    Ok(counter.bytes)
}

fn push_hex_bytes(output: &mut String, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    output.reserve(bytes.len() * 2);
    for &byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionProfile {
    Compact,
    Balanced,
    Rich,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionOmission {
    ExtendedSnippets,
    FullContent,
    SemanticNeighbors,
    RelatedObjects,
    Geometry,
    Fidelity,
    Provenance,
    MatchedRanges,
    RankingComponents,
    VisualReferences,
    RelationshipHints,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProjectionSelection {
    pub adaptive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_profile: Option<ProjectionProfile>,
    pub selected_profile: ProjectionProfile,
    pub omitted_evidence: Vec<ProjectionOmission>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DocumentReference {
    pub id: String,
    pub sha256: String,
}

impl From<&DocumentSource> for DocumentReference {
    fn from(source: &DocumentSource) -> Self {
        Self {
            id: source.id(),
            sha256: source.sha256().to_owned(),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutputLimits {
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub text_truncated: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub warnings_truncated: bool,
    pub continuation_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_items: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returned_items: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_warnings: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returned_warnings: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projection: Option<ProjectionSelection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_fields: Option<Vec<String>>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentEnvelope<T>
where
    T: Serialize,
{
    pub schema: &'static str,
    pub engine: &'static str,
    pub document: DocumentReference,
    pub result: T,
    pub warnings: Vec<Diagnostic>,
    pub limits: OutputLimits,
}

impl<T> AgentEnvelope<T>
where
    T: Serialize,
{
    pub fn complete(source: &DocumentSource, result: T) -> Self {
        Self::with_warnings(source, result, Vec::new())
    }

    pub fn with_warnings(source: &DocumentSource, result: T, warnings: Vec<Diagnostic>) -> Self {
        Self {
            schema: AGENT_SCHEMA,
            engine: env!("CARGO_PKG_VERSION"),
            document: source.into(),
            result,
            warnings: consolidate_warnings(warnings),
            limits: OutputLimits::default(),
        }
    }

    pub fn with_limits(
        source: &DocumentSource,
        result: T,
        warnings: Vec<Diagnostic>,
        limits: OutputLimits,
    ) -> Self {
        Self {
            schema: AGENT_SCHEMA,
            engine: env!("CARGO_PKG_VERSION"),
            document: source.into(),
            result,
            warnings: consolidate_warnings(warnings),
            limits,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentErrorRecord {
    pub code: String,
    pub exit_code: u8,
    pub message: String,
    pub effect: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<ErrorLocation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_font: Option<docsight_core::FontRequirement>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentErrorEnvelope {
    pub schema: &'static str,
    pub engine: &'static str,
    pub error: AgentErrorRecord,
}

impl AgentErrorEnvelope {
    pub fn from_error(error: &DocsightError) -> Self {
        let diag = error.diagnostic();
        let object = match error {
            DocsightError::ObjectNotFound { object } => Some(object.clone()),
            _ => None,
        };
        let location = error.error_location().cloned();
        Self {
            schema: AGENT_SCHEMA,
            engine: env!("CARGO_PKG_VERSION"),
            error: AgentErrorRecord {
                code: diag.code,
                exit_code: error.exit_code(),
                message: diag.message,
                effect: diag.effect,
                object,
                location,
                required_font: error.font_requirement().cloned(),
            },
        }
    }
}

pub struct ContinuationToken;

impl ContinuationToken {
    pub fn encode(command: &str, offset: usize, sha256: &str) -> String {
        let prefix = if sha256.len() > 16 {
            &sha256[..16]
        } else {
            sha256
        };
        let raw = format!("{command}:{offset}:{prefix}");
        let mut encoded = String::with_capacity(raw.len() * 2);
        push_hex_bytes(&mut encoded, raw.as_bytes());
        encoded
    }

    pub fn decode(
        token: &str,
        expected_command: &str,
        expected_sha256: &str,
    ) -> Result<usize, DocsightError> {
        if token.is_empty() || !token.len().is_multiple_of(2) {
            return Err(DocsightError::InvalidArgument {
                message: "continuation token format is invalid".to_owned(),
            });
        }

        let mut bytes: SmallVec<[u8; 64]> = SmallVec::with_capacity(token.len() / 2);
        for i in (0..token.len()).step_by(2) {
            let chunk = &token[i..i + 2];
            bytes.push(u8::from_str_radix(chunk, 16).map_err(|_| {
                DocsightError::InvalidArgument {
                    message: "continuation token contains invalid hex characters".to_owned(),
                }
            })?);
        }

        let raw = std::str::from_utf8(&bytes).map_err(|_| DocsightError::InvalidArgument {
            message: "continuation token is not valid UTF-8".to_owned(),
        })?;

        let parts: Vec<&str> = raw.split(':').collect();
        if parts.len() != 3 {
            return Err(DocsightError::InvalidArgument {
                message: "continuation token payload is invalid".to_owned(),
            });
        }

        let cmd = parts[0];
        let off_str = parts[1];
        let digest_prefix = parts[2];

        if cmd != expected_command {
            return Err(DocsightError::InvalidArgument {
                message: format!(
                    "continuation token was created for '{cmd}' but received for '{expected_command}'"
                ),
            });
        }

        let canonical_digest_prefix = digest_prefix.len() == 16
            && digest_prefix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        if !canonical_digest_prefix
            || !expected_sha256
                .as_bytes()
                .starts_with(digest_prefix.as_bytes())
        {
            return Err(DocsightError::InvalidArgument {
                message: "continuation token does not match the target document".to_owned(),
            });
        }

        off_str
            .parse::<usize>()
            .map_err(|_| DocsightError::InvalidArgument {
                message: "continuation token offset is not a valid integer".to_owned(),
            })
    }
}

fn validate_continuation_offset(
    token: Option<&str>,
    offset: usize,
    total_items: usize,
) -> Result<(), DocsightError> {
    if token.is_some() && offset >= total_items {
        return Err(DocsightError::InvalidArgument {
            message: "continuation token offset is outside the current result set".to_owned(),
        });
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningMode {
    #[default]
    Full,
    Summary,
    Codes,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WarningSummaryRecord {
    pub code: String,
    pub severity: docsight_core::DiagnosticSeverity,
    pub count: u64,
    pub sample_message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_object: Option<docsight_core::ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_page: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WarningCodeRecord {
    pub code: String,
    pub severity: docsight_core::DiagnosticSeverity,
    pub count: u64,
}

#[derive(Serialize)]
struct BorrowedAgentEnvelope<'a, T: Serialize> {
    schema: &'static str,
    engine: &'static str,
    document: &'a DocumentReference,
    result: &'a T,
    warnings: &'a [Diagnostic],
    limits: &'a OutputLimits,
}

#[derive(Serialize)]
struct FormattedAgentEnvelope<'a, T: Serialize> {
    schema: &'static str,
    engine: &'static str,
    document: &'a DocumentReference,
    result: &'a T,
    warnings: &'a [serde_json::Value],
    limits: &'a OutputLimits,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct QueryLimits {
    pub max_bytes: Option<usize>,
    pub max_items: Option<usize>,
    pub text_limit: Option<usize>,
    pub continue_token: Option<String>,
    pub select: Option<Vec<String>>,
    pub budget_bytes: Option<usize>,
    pub budget_profile: Option<ProjectionProfile>,
    pub warning_mode: WarningMode,
}

fn severity_sort_key(severity: docsight_core::DiagnosticSeverity) -> u8 {
    match severity {
        docsight_core::DiagnosticSeverity::Warning => 0,
        docsight_core::DiagnosticSeverity::Error => 1,
    }
}

pub fn summarize_warnings(warnings: &[Diagnostic]) -> Vec<WarningSummaryRecord> {
    let mut grouped: FxHashMap<(&str, u8), WarningSummaryRecord> = FxHashMap::default();
    for warning in warnings {
        let count = u64::from(warning.occurrences.unwrap_or(1));
        let key = (warning.code.as_str(), severity_sort_key(warning.severity));
        grouped
            .entry(key)
            .and_modify(|entry| {
                entry.count = entry.count.saturating_add(count);
            })
            .or_insert_with(|| WarningSummaryRecord {
                code: warning.code.clone(),
                severity: warning.severity,
                count,
                sample_message: warning.message.clone(),
                sample_object: warning.object,
                sample_page: warning.page,
            });
    }
    let mut records: Vec<WarningSummaryRecord> = grouped.into_values().collect();
    records.sort_by(|left, right| {
        left.code
            .cmp(&right.code)
            .then_with(|| severity_sort_key(left.severity).cmp(&severity_sort_key(right.severity)))
    });
    records
}

pub fn warning_codes(warnings: &[Diagnostic]) -> Vec<WarningCodeRecord> {
    let mut grouped: FxHashMap<(&str, u8), WarningCodeRecord> = FxHashMap::default();
    for warning in warnings {
        let count = u64::from(warning.occurrences.unwrap_or(1));
        let key = (warning.code.as_str(), severity_sort_key(warning.severity));
        grouped
            .entry(key)
            .and_modify(|entry| {
                entry.count = entry.count.saturating_add(count);
            })
            .or_insert_with(|| WarningCodeRecord {
                code: warning.code.clone(),
                severity: warning.severity,
                count,
            });
    }
    let mut records: Vec<WarningCodeRecord> = grouped.into_values().collect();
    records.sort_by(|left, right| {
        left.code
            .cmp(&right.code)
            .then_with(|| severity_sort_key(left.severity).cmp(&severity_sort_key(right.severity)))
    });
    records
}

pub fn format_warnings_json(
    warnings: &[Diagnostic],
    mode: WarningMode,
) -> Result<Vec<serde_json::Value>, DocsightError> {
    let map_err = |error: serde_json::Error| DocsightError::MalformedDocument {
        message: error.to_string(),
    };
    match mode {
        WarningMode::Full => consolidate_warnings(warnings.to_vec())
            .into_iter()
            .map(|warning| serde_json::to_value(warning).map_err(map_err))
            .collect(),
        WarningMode::Summary => summarize_warnings(warnings)
            .into_iter()
            .map(|warning| serde_json::to_value(warning).map_err(map_err))
            .collect(),
        WarningMode::Codes => warning_codes(warnings)
            .into_iter()
            .map(|warning| serde_json::to_value(warning).map_err(map_err))
            .collect(),
    }
}

pub fn encode_envelope<T: Serialize>(
    envelope: &AgentEnvelope<T>,
    mode: WarningMode,
) -> Result<Vec<u8>, DocsightError> {
    if mode == WarningMode::Full {
        return serde_json::to_vec(envelope).map_err(|error| DocsightError::MalformedDocument {
            message: error.to_string(),
        });
    }
    let formatted = format_warnings_json(&envelope.warnings, mode)?;
    let wire = FormattedAgentEnvelope {
        schema: envelope.schema,
        engine: envelope.engine,
        document: &envelope.document,
        result: &envelope.result,
        warnings: &formatted,
        limits: &envelope.limits,
    };
    serde_json::to_vec(&wire).map_err(|error| DocsightError::MalformedDocument {
        message: error.to_string(),
    })
}

pub fn encode_envelope_with_formatted_warnings<T: Serialize>(
    source: &DocumentSource,
    result: &T,
    warnings: &[serde_json::Value],
    limits: &OutputLimits,
) -> Result<Vec<u8>, DocsightError> {
    let doc_ref = DocumentReference::from(source);
    let wire = FormattedAgentEnvelope {
        schema: AGENT_SCHEMA,
        engine: env!("CARGO_PKG_VERSION"),
        document: &doc_ref,
        result,
        warnings,
        limits,
    };
    serde_json::to_vec(&wire).map_err(|error| DocsightError::MalformedDocument {
        message: error.to_string(),
    })
}

pub fn envelope_json_len<T: Serialize>(
    doc_ref: &DocumentReference,
    result: &T,
    warnings: &[Diagnostic],
    limits: &OutputLimits,
) -> Result<usize, DocsightError> {
    let wire = BorrowedAgentEnvelope {
        schema: AGENT_SCHEMA,
        engine: env!("CARGO_PKG_VERSION"),
        document: doc_ref,
        result,
        warnings,
        limits,
    };
    serialized_json_len(&wire)
}

pub fn envelope_with_formatted_warnings_len<T: Serialize>(
    doc_ref: &DocumentReference,
    result: &T,
    warnings: &[serde_json::Value],
    limits: &OutputLimits,
) -> Result<usize, DocsightError> {
    let wire = FormattedAgentEnvelope {
        schema: AGENT_SCHEMA,
        engine: env!("CARGO_PKG_VERSION"),
        document: doc_ref,
        result,
        warnings,
        limits,
    };
    serialized_json_len(&wire)
}

pub fn write_envelope_with_formatted_warnings<T: Serialize, W: Write>(
    doc_ref: &DocumentReference,
    result: &T,
    warnings: &[serde_json::Value],
    limits: &OutputLimits,
    writer: &mut W,
) -> Result<(), DocsightError> {
    let wire = FormattedAgentEnvelope {
        schema: AGENT_SCHEMA,
        engine: env!("CARGO_PKG_VERSION"),
        document: doc_ref,
        result,
        warnings,
        limits,
    };
    serde_json::to_writer(writer, &wire).map_err(|error| DocsightError::MalformedDocument {
        message: error.to_string(),
    })
}

pub fn fit_warning_count<F>(
    total_warnings: usize,
    mut fits_at: F,
) -> Result<Option<usize>, DocsightError>
where
    F: FnMut(usize, bool) -> Result<bool, DocsightError>,
{
    if fits_at(total_warnings, false)? {
        return Ok(Some(total_warnings));
    }
    if total_warnings == 0 {
        return Ok(None);
    }
    if !fits_at(0, true)? {
        return Ok(None);
    }
    let mut lo = 0_usize;
    let mut hi = total_warnings - 1;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits_at(mid, true)? {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Ok(Some(lo))
}

fn has_profile_switching_cap(limits: &QueryLimits) -> bool {
    limits.budget_profile.is_none()
        && limits
            .budget_bytes
            .is_some_and(|budget| limits.max_bytes.is_some_and(|max| max < budget))
}

pub fn build_single_envelope_bytes(
    source: &DocumentSource,
    result: &serde_json::Value,
    warnings: &[Diagnostic],
    text_truncated: bool,
    limits: &QueryLimits,
) -> Result<Vec<u8>, DocsightError> {
    let warnings = consolidate_warnings(warnings.to_vec());
    let doc_ref = DocumentReference::from(source);
    let formatted_warnings = if limits.warning_mode == WarningMode::Full {
        None
    } else {
        Some(format_warnings_json(&warnings, limits.warning_mode)?)
    };
    let total_warnings = formatted_warnings
        .as_deref()
        .map_or(warnings.len(), <[serde_json::Value]>::len);

    let limits_for = |w_count: usize, warnings_truncated: bool| OutputLimits {
        text_truncated,
        warnings_truncated,
        total_warnings: warnings_truncated.then_some(total_warnings),
        returned_warnings: warnings_truncated.then_some(w_count),
        ..OutputLimits::default()
    };

    let serialize = |projected: &serde_json::Value,
                     projected_limits: &OutputLimits,
                     w_count: usize,
                     capacity: usize|
     -> Result<Vec<u8>, DocsightError> {
        let mut bytes = Vec::with_capacity(capacity.saturating_add(1));
        match formatted_warnings.as_deref() {
            None => {
                let wire = BorrowedAgentEnvelope {
                    schema: AGENT_SCHEMA,
                    engine: env!("CARGO_PKG_VERSION"),
                    document: &doc_ref,
                    result: projected,
                    warnings: &warnings[..w_count],
                    limits: projected_limits,
                };
                serde_json::to_writer(&mut bytes, &wire).map_err(|error| {
                    DocsightError::MalformedDocument {
                        message: error.to_string(),
                    }
                })?;
            }
            Some(all_formatted) => {
                write_envelope_with_formatted_warnings(
                    &doc_ref,
                    projected,
                    &all_formatted[..w_count],
                    projected_limits,
                    &mut bytes,
                )?;
            }
        }
        bytes.push(b'\n');
        Ok(bytes)
    };

    let Some(max_bytes) = limits.max_bytes else {
        let output_limits = limits_for(total_warnings, false);
        let (projected, projected_limits, _) = select_adaptive_projection(
            &doc_ref,
            result,
            &warnings,
            formatted_warnings.as_deref(),
            &output_limits,
            limits,
        )?
        .ok_or_else(|| budget_too_small_error(limits))?;
        return serialize(projected.as_ref(), &projected_limits, total_warnings, 0);
    };

    let full_limits = limits_for(total_warnings, false);
    let (full_projected, full_projected_limits, full_len) = select_adaptive_projection(
        &doc_ref,
        result,
        &warnings,
        formatted_warnings.as_deref(),
        &full_limits,
        limits,
    )?
    .ok_or_else(|| budget_too_small_error(limits))?;
    let full_bytes = full_len.unwrap_or(0);
    if full_bytes
        .checked_add(1)
        .is_some_and(|bytes| bytes <= max_bytes)
    {
        return serialize(
            full_projected.as_ref(),
            &full_projected_limits,
            total_warnings,
            full_bytes,
        );
    }
    drop(full_projected);

    let mut saw_budget_failure = false;
    let fitted = if has_profile_switching_cap(limits) {
        let mut found = None;
        for w_count in (0..total_warnings).rev() {
            let output_limits = limits_for(w_count, true);
            let active_warnings = if limits.warning_mode == WarningMode::Full {
                &warnings[..w_count]
            } else {
                &warnings[..]
            };
            let active_formatted = formatted_warnings.as_deref().map(|all| &all[..w_count]);
            let Some((_, _, encoded_len)) = select_adaptive_projection(
                &doc_ref,
                result,
                active_warnings,
                active_formatted,
                &output_limits,
                limits,
            )?
            else {
                saw_budget_failure = true;
                break;
            };
            if encoded_len
                .unwrap_or(0)
                .checked_add(1)
                .is_some_and(|bytes| bytes <= max_bytes)
            {
                found = Some(w_count);
                break;
            }
        }
        found
    } else {
        fit_warning_count(total_warnings, |w_count, w_truncated| {
            if !w_truncated {
                return Ok(false);
            }
            let output_limits = limits_for(w_count, true);
            let active_warnings = if limits.warning_mode == WarningMode::Full {
                &warnings[..w_count]
            } else {
                &warnings[..]
            };
            let active_formatted = formatted_warnings.as_deref().map(|all| &all[..w_count]);
            let Some((_, _, encoded_len)) = select_adaptive_projection(
                &doc_ref,
                result,
                active_warnings,
                active_formatted,
                &output_limits,
                limits,
            )?
            else {
                saw_budget_failure = true;
                return Ok(false);
            };
            Ok(encoded_len
                .unwrap_or(0)
                .checked_add(1)
                .is_some_and(|bytes| bytes <= max_bytes))
        })?
    };

    let Some(best_w) = fitted else {
        if saw_budget_failure {
            return Err(budget_too_small_error(limits));
        }
        return Err(DocsightError::InvalidArgument {
            message: format!(
                "--max-bytes {max_bytes} is smaller than the requested single-result payload; increase the cap or use --select to reduce the output"
            ),
        });
    };

    let output_limits = limits_for(best_w, best_w < total_warnings);
    let active_warnings = if limits.warning_mode == WarningMode::Full {
        &warnings[..best_w]
    } else {
        &warnings[..]
    };
    let active_formatted = formatted_warnings.as_deref().map(|all| &all[..best_w]);
    let (projected, projected_limits, encoded_len) = select_adaptive_projection(
        &doc_ref,
        result,
        active_warnings,
        active_formatted,
        &output_limits,
        limits,
    )?
    .ok_or_else(|| budget_too_small_error(limits))?;
    serialize(
        projected.as_ref(),
        &projected_limits,
        best_w,
        encoded_len.unwrap_or(0),
    )
}

/// Merges diagnostics that repeat the same code, severity, message, effect and page, as happens
/// when one condition affects many objects, keeping the first occurrence's position and recording
/// how many diagnostics were merged. The object survives only if every merged diagnostic names it.
pub fn consolidate_warnings(warnings: Vec<Diagnostic>) -> Vec<Diagnostic> {
    let mut merged: Vec<Diagnostic> = Vec::with_capacity(warnings.len());
    let mut positions: FxHashMap<u64, SmallVec<[usize; 1]>> = FxHashMap::default();
    for warning in warnings {
        let key_hash = diagnostic_key_hash(&warning);
        let matched = positions.get(&key_hash).and_then(|bucket| {
            bucket.iter().copied().find(|&position| {
                let existing = &merged[position];
                existing.code == warning.code
                    && existing.severity == warning.severity
                    && existing.message == warning.message
                    && existing.effect == warning.effect
                    && existing.page == warning.page
            })
        });
        match matched {
            Some(position) => {
                let existing = &mut merged[position];
                let total = existing
                    .occurrences
                    .unwrap_or(1)
                    .saturating_add(warning.occurrences.unwrap_or(1));
                existing.occurrences = Some(total);
                if existing.object != warning.object {
                    existing.object = None;
                }
            }
            None => {
                let position = merged.len();
                positions.entry(key_hash).or_default().push(position);
                merged.push(warning);
            }
        }
    }
    merged
}

fn diagnostic_key_hash(warning: &Diagnostic) -> u64 {
    let mut hasher = FxHasher::default();
    hasher.write(warning.code.as_bytes());
    hasher.write_u8(0xff);
    hasher.write_u8(u8::from(
        warning.severity == docsight_core::DiagnosticSeverity::Error,
    ));
    hasher.write(warning.message.as_bytes());
    hasher.write_u8(0xff);
    hasher.write(warning.effect.as_bytes());
    hasher.write_u8(0xff);
    match warning.page {
        Some(page) => {
            hasher.write_u8(1);
            hasher.write_u32(page);
        }
        None => hasher.write_u8(0),
    }
    hasher.finish()
}

pub fn apply_text_limit(text: &str, limit: Option<usize>) -> (String, bool) {
    if let Some(max) = limit
        && text.chars().count() > max
    {
        let truncated: String = text.chars().take(max).collect();
        return (truncated, true);
    }
    (text.to_owned(), false)
}

pub fn truncate_json_text_fields(val: &mut serde_json::Value, max_len: usize) -> bool {
    match val {
        serde_json::Value::String(_) => false,
        serde_json::Value::Array(arr) => {
            let mut truncated = false;
            for item in arr {
                truncated = truncate_json_text_fields(item, max_len) || truncated;
            }
            truncated
        }
        serde_json::Value::Object(map) => {
            let mut truncated = false;
            for (key, value) in map {
                if is_text_field(key) {
                    if let serde_json::Value::String(text) = value {
                        if text.chars().count() > max_len {
                            *text = text.chars().take(max_len).collect();
                            truncated = true;
                        }
                    } else {
                        truncated = truncate_json_text_fields(value, max_len) || truncated;
                    }
                } else if matches!(
                    value,
                    serde_json::Value::Array(_) | serde_json::Value::Object(_)
                ) {
                    truncated = truncate_json_text_fields(value, max_len) || truncated;
                }
            }
            truncated
        }
        _ => false,
    }
}

fn is_text_field(field: &str) -> bool {
    matches!(
        field,
        "text" | "text_fragment" | "text_snippet" | "alt_text" | "caption" | "label" | "details"
    )
}

pub fn project_json(val: &serde_json::Value, select: &[String]) -> serde_json::Value {
    if select.is_empty() {
        return val.clone();
    }
    match val {
        serde_json::Value::Object(map) => {
            let direct_matches: Vec<&String> =
                select.iter().filter(|k| map.contains_key(*k)).collect();
            if !direct_matches.is_empty() {
                let mut projected = serde_json::Map::new();
                for key in select {
                    if let Some(v) = map.get(key) {
                        projected.insert(key.clone(), v.clone());
                    }
                }
                serde_json::Value::Object(projected)
            } else {
                let mut projected = serde_json::Map::new();
                for (k, v) in map {
                    if let serde_json::Value::Array(arr) = v {
                        let inner_projected: Vec<serde_json::Value> =
                            arr.iter().map(|item| project_json(item, select)).collect();
                        projected.insert(k.clone(), serde_json::Value::Array(inner_projected));
                    } else {
                        projected.insert(k.clone(), v.clone());
                    }
                }
                serde_json::Value::Object(projected)
            }
        }
        serde_json::Value::Array(arr) => {
            let projected: Vec<serde_json::Value> =
                arr.iter().map(|item| project_json(item, select)).collect();
            serde_json::Value::Array(projected)
        }
        other => other.clone(),
    }
}

pub fn validate_projection(
    val: &serde_json::Value,
    select: &[String],
) -> Result<(), DocsightError> {
    if select.is_empty() {
        return Ok(());
    }
    let unknown: Vec<&String> = select
        .iter()
        .filter(|key| !value_contains_key(val, key))
        .collect();
    if !unknown.is_empty() {
        let names: Vec<String> = unknown.iter().map(|key| key.to_string()).collect();
        let mut available = BTreeSet::new();
        collect_selectable_keys(val, &mut available);
        let available: Vec<&str> = available.into_iter().collect();
        return Err(DocsightError::InvalidArgument {
            message: format!(
                "--select fields do not exist in the result: {}; selectable fields here are: {}",
                names.join(", "),
                available.join(", ")
            ),
        });
    }
    Ok(())
}

fn collect_selectable_keys<'a>(val: &'a serde_json::Value, out: &mut BTreeSet<&'a str>) {
    match val {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                out.insert(key.as_str());
                collect_selectable_keys(value, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_selectable_keys(item, out);
            }
        }
        _ => {}
    }
}

fn value_contains_key(val: &serde_json::Value, key: &str) -> bool {
    match val {
        serde_json::Value::Object(map) => {
            if map.contains_key(key) {
                return true;
            }
            map.values().any(|value| value_contains_key(value, key))
        }
        serde_json::Value::Array(arr) => arr.iter().any(|item| value_contains_key(item, key)),
        _ => false,
    }
}

fn remove_evidence_field(
    map: &mut serde_json::Map<String, serde_json::Value>,
    field: &str,
    omission: ProjectionOmission,
    omissions: &mut BTreeSet<ProjectionOmission>,
) {
    if map.remove(field).is_some() {
        omissions.insert(omission);
    }
}

fn clear_array_field(
    map: &mut serde_json::Map<String, serde_json::Value>,
    field: &str,
    omission: ProjectionOmission,
    omissions: &mut BTreeSet<ProjectionOmission>,
) {
    if let Some(serde_json::Value::Array(values)) = map.get_mut(field)
        && !values.is_empty()
    {
        values.clear();
        omissions.insert(omission);
    }
}

fn reduce_candidate_evidence(
    candidates: &mut serde_json::Value,
    omissions: &mut BTreeSet<ProjectionOmission>,
) {
    let serde_json::Value::Array(candidates) = candidates else {
        return;
    };
    for candidate in candidates {
        let serde_json::Value::Object(candidate) = candidate else {
            continue;
        };
        remove_evidence_field(
            candidate,
            "matched_range",
            ProjectionOmission::MatchedRanges,
            omissions,
        );
        clear_array_field(
            candidate,
            "reasons",
            ProjectionOmission::RankingComponents,
            omissions,
        );
    }
}

fn project_context_result(
    result: &mut serde_json::Map<String, serde_json::Value>,
    profile: ProjectionProfile,
    omissions: &mut BTreeSet<ProjectionOmission>,
) {
    if !result.contains_key("selection") || !result.contains_key("total_candidates") {
        return;
    }
    if let Some(serde_json::Value::Object(context)) = result.get_mut("context") {
        remove_evidence_field(
            context,
            "content",
            ProjectionOmission::FullContent,
            omissions,
        );
        remove_evidence_field(
            context,
            "related",
            ProjectionOmission::RelatedObjects,
            omissions,
        );
        if profile == ProjectionProfile::Compact {
            remove_evidence_field(
                context,
                "neighbors",
                ProjectionOmission::SemanticNeighbors,
                omissions,
            );
            remove_evidence_field(context, "geometry", ProjectionOmission::Geometry, omissions);
            remove_evidence_field(context, "fidelity", ProjectionOmission::Fidelity, omissions);
            remove_evidence_field(
                context,
                "provenance",
                ProjectionOmission::Provenance,
                omissions,
            );
        }
    }
    if profile == ProjectionProfile::Compact {
        if let Some(serde_json::Value::Object(selection)) = result.get_mut("selection") {
            remove_evidence_field(
                selection,
                "matched_range",
                ProjectionOmission::MatchedRanges,
                omissions,
            );
            clear_array_field(
                selection,
                "reasons",
                ProjectionOmission::RankingComponents,
                omissions,
            );
        }
        if let Some(candidates) = result.get_mut("candidates") {
            reduce_candidate_evidence(candidates, omissions);
        }
    }
}

fn project_resolve_result(
    result: &mut serde_json::Map<String, serde_json::Value>,
    profile: ProjectionProfile,
    omissions: &mut BTreeSet<ProjectionOmission>,
) {
    if profile != ProjectionProfile::Compact
        || result.contains_key("selection")
        || !result.contains_key("query")
        || !result.contains_key("total_candidates")
    {
        return;
    }
    if let Some(candidates) = result.get_mut("candidates") {
        reduce_candidate_evidence(candidates, omissions);
    }
}

fn project_viewport_result(
    result: &mut serde_json::Map<String, serde_json::Value>,
    profile: ProjectionProfile,
    omissions: &mut BTreeSet<ProjectionOmission>,
) {
    if !result.contains_key("target")
        || !result.contains_key("scope_pages")
        || !result.contains_key("objects")
    {
        return;
    }
    if profile != ProjectionProfile::Rich {
        clear_array_field(
            result,
            "visual_references",
            ProjectionOmission::VisualReferences,
            omissions,
        );
    }
    if profile != ProjectionProfile::Compact {
        return;
    }
    let Some(serde_json::Value::Array(objects)) = result.get_mut("objects") else {
        return;
    };
    for object in objects {
        let serde_json::Value::Object(object) = object else {
            continue;
        };
        let Some(serde_json::Value::Array(relationships)) = object.get_mut("relationships") else {
            continue;
        };
        let original_len = relationships.len();
        relationships.retain(|relationship| {
            relationship
                .get("role")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|role| matches!(role, "target" | "parent_heading"))
        });
        if relationships.len() != original_len {
            omissions.insert(ProjectionOmission::RelationshipHints);
        }
    }
}

fn cap_text_snippets(
    value: &mut serde_json::Value,
    max_chars: usize,
    omissions: &mut BTreeSet<ProjectionOmission>,
) {
    match value {
        serde_json::Value::Array(values) => {
            for value in values {
                cap_text_snippets(value, max_chars, omissions);
            }
        }
        serde_json::Value::Object(map) => {
            let shortened = if let Some(serde_json::Value::String(text)) =
                map.get_mut("text_snippet")
                && text.chars().count() > max_chars
            {
                *text = text.chars().take(max_chars).collect();
                true
            } else {
                false
            };
            if shortened {
                map.insert("text_truncated".to_owned(), serde_json::Value::Bool(true));
                omissions.insert(ProjectionOmission::ExtendedSnippets);
            }
            for value in map.values_mut() {
                cap_text_snippets(value, max_chars, omissions);
            }
        }
        _ => {}
    }
}

fn project_agent_result_cow<'a>(
    result: &'a serde_json::Value,
    profile: ProjectionProfile,
) -> (Cow<'a, serde_json::Value>, Vec<ProjectionOmission>) {
    if profile == ProjectionProfile::Rich {
        return (Cow::Borrowed(result), Vec::new());
    }
    let mut projected = result.clone();
    let mut omissions = BTreeSet::new();
    if let serde_json::Value::Object(map) = &mut projected {
        project_context_result(map, profile, &mut omissions);
        project_resolve_result(map, profile, &mut omissions);
        project_viewport_result(map, profile, &mut omissions);
    }
    let snippet_limit = match profile {
        ProjectionProfile::Compact => 80,
        ProjectionProfile::Balanced => 160,
        ProjectionProfile::Rich => usize::MAX,
    };
    cap_text_snippets(&mut projected, snippet_limit, &mut omissions);
    (Cow::Owned(projected), omissions.into_iter().collect())
}

fn projection_profiles(limits: &QueryLimits) -> Option<Vec<ProjectionProfile>> {
    if let Some(profile) = limits.budget_profile {
        return Some(vec![profile]);
    }
    limits.budget_bytes.map(|_| {
        vec![
            ProjectionProfile::Rich,
            ProjectionProfile::Balanced,
            ProjectionProfile::Compact,
        ]
    })
}

type AdaptiveProjection<'a> = (Cow<'a, serde_json::Value>, OutputLimits, Option<usize>);

fn select_adaptive_projection<'a>(
    doc_ref: &DocumentReference,
    result: &'a serde_json::Value,
    warnings: &[Diagnostic],
    formatted_warnings: Option<&[serde_json::Value]>,
    output_limits: &OutputLimits,
    limits: &QueryLimits,
) -> Result<Option<AdaptiveProjection<'a>>, DocsightError> {
    let Some(profiles) = projection_profiles(limits) else {
        let len = if limits.max_bytes.is_some() {
            Some(match formatted_warnings {
                Some(formatted) => {
                    envelope_with_formatted_warnings_len(doc_ref, result, formatted, output_limits)?
                }
                None => envelope_json_len(doc_ref, result, warnings, output_limits)?,
            })
        } else {
            None
        };
        return Ok(Some((Cow::Borrowed(result), output_limits.clone(), len)));
    };
    let budget_formatted = if limits.budget_bytes.is_some()
        && limits.warning_mode != WarningMode::Full
        && formatted_warnings.is_none()
    {
        Some(format_warnings_json(warnings, limits.warning_mode)?)
    } else {
        None
    };
    for profile in profiles {
        let (projected, omitted_evidence) = project_agent_result_cow(result, profile);
        let mut projected_limits = output_limits.clone();
        projected_limits.text_truncated = projected_limits.text_truncated
            || omitted_evidence.contains(&ProjectionOmission::ExtendedSnippets);
        projected_limits.projection = Some(ProjectionSelection {
            adaptive: limits.budget_bytes.is_some() && limits.budget_profile.is_none(),
            budget_bytes: limits.budget_bytes,
            requested_profile: limits.budget_profile,
            selected_profile: profile,
            omitted_evidence,
        });
        let fits = if let Some(budget_bytes) = limits.budget_bytes {
            let budget_len = match limits.warning_mode {
                WarningMode::Full => {
                    envelope_json_len(doc_ref, projected.as_ref(), warnings, &projected_limits)?
                }
                _ => {
                    let active_formatted = formatted_warnings
                        .or(budget_formatted.as_deref())
                        .ok_or_else(|| DocsightError::MalformedDocument {
                            message: "formatted warnings buffer missing".to_owned(),
                        })?;
                    envelope_with_formatted_warnings_len(
                        doc_ref,
                        projected.as_ref(),
                        active_formatted,
                        &projected_limits,
                    )?
                }
            };
            budget_len
                .checked_add(1)
                .is_some_and(|bytes| bytes <= budget_bytes)
        } else {
            true
        };
        if fits {
            let len = if limits.max_bytes.is_some() {
                Some(match formatted_warnings {
                    Some(formatted) => envelope_with_formatted_warnings_len(
                        doc_ref,
                        projected.as_ref(),
                        formatted,
                        &projected_limits,
                    )?,
                    None => {
                        envelope_json_len(doc_ref, projected.as_ref(), warnings, &projected_limits)?
                    }
                })
            } else {
                None
            };
            return Ok(Some((projected, projected_limits, len)));
        }
    }
    Ok(None)
}

fn try_adaptive_agent_envelope(
    source: &DocumentSource,
    result: &serde_json::Value,
    warnings: &[Diagnostic],
    output_limits: &OutputLimits,
    limits: &QueryLimits,
) -> Result<Option<AgentEnvelope<serde_json::Value>>, DocsightError> {
    let doc_ref = DocumentReference::from(source);
    let Some((projected, projected_limits, _)) =
        select_adaptive_projection(&doc_ref, result, warnings, None, output_limits, limits)?
    else {
        return Ok(None);
    };
    Ok(Some(AgentEnvelope::with_limits(
        source,
        projected.into_owned(),
        warnings.to_vec(),
        projected_limits,
    )))
}

fn budget_too_small_error(limits: &QueryLimits) -> DocsightError {
    let budget_bytes = limits.budget_bytes.unwrap_or(0);
    let profile = limits
        .budget_profile
        .map(|profile| {
            let name = match profile {
                ProjectionProfile::Compact => "compact",
                ProjectionProfile::Balanced => "balanced",
                ProjectionProfile::Rich => "rich",
            };
            format!(" for the requested {name} profile")
        })
        .unwrap_or_default();
    DocsightError::InvalidArgument {
        message: format!(
            "--budget {budget_bytes} bytes is smaller than the minimum deterministic projection{profile}; increase the budget or reduce the requested evidence"
        ),
    }
}

pub fn adaptive_agent_envelope(
    source: &DocumentSource,
    result: serde_json::Value,
    warnings: Vec<Diagnostic>,
    output_limits: OutputLimits,
    limits: &QueryLimits,
) -> Result<AgentEnvelope<serde_json::Value>, DocsightError> {
    try_adaptive_agent_envelope(source, &result, &warnings, &output_limits, limits)?
        .ok_or_else(|| budget_too_small_error(limits))
}

pub fn apply_collection_limits<T: Clone>(
    items: &[T],
    limits: &QueryLimits,
    command: &str,
    sha256: &str,
) -> Result<(Vec<T>, OutputLimits), DocsightError> {
    let start_offset = if let Some(ref token) = limits.continue_token {
        ContinuationToken::decode(token, command, sha256)?
    } else {
        0
    };

    let total_items = items.len();
    validate_continuation_offset(limits.continue_token.as_deref(), start_offset, total_items)?;
    if start_offset >= total_items {
        return Ok((
            Vec::new(),
            OutputLimits {
                truncated: false,
                text_truncated: false,
                warnings_truncated: false,
                continuation_token: None,
                total_items: Some(total_items),
                returned_items: Some(0),
                total_warnings: None,
                returned_warnings: None,
                projection: None,
                selected_fields: limits.select.clone(),
            },
        ));
    }

    let available = &items[start_offset..];
    let count = if let Some(max_items) = limits.max_items {
        available.len().min(max_items)
    } else {
        available.len()
    };

    let selected: Vec<T> = available[..count].to_vec();
    let next_offset = start_offset + count;
    let truncated = next_offset < total_items;
    let continuation_token = if truncated {
        Some(ContinuationToken::encode(command, next_offset, sha256))
    } else {
        None
    };

    Ok((
        selected,
        OutputLimits {
            truncated,
            text_truncated: false,
            warnings_truncated: false,
            continuation_token,
            total_items: Some(total_items),
            returned_items: Some(count),
            selected_fields: limits.select.clone(),
            total_warnings: None,
            returned_warnings: None,
            projection: None,
        },
    ))
}

pub fn apply_bounded_collection<T: Clone + Serialize, F>(
    items: &[T],
    limits: &QueryLimits,
    command: &str,
    source: &DocumentSource,
    warnings: Vec<Diagnostic>,
    wrap_result: F,
) -> Result<AgentEnvelope<serde_json::Value>, DocsightError>
where
    F: Fn(Vec<T>) -> Result<serde_json::Value, DocsightError>,
{
    let warnings = consolidate_warnings(warnings);
    let doc_ref = DocumentReference::from(source);
    let start_offset = if let Some(ref token) = limits.continue_token {
        ContinuationToken::decode(token, command, source.sha256())?
    } else {
        0
    };

    let total_items = items.len();
    validate_continuation_offset(limits.continue_token.as_deref(), start_offset, total_items)?;
    let available = if start_offset < total_items {
        &items[start_offset..]
    } else {
        &[]
    };

    let max_count = if let Some(max_items) = limits.max_items {
        available.len().min(max_items)
    } else {
        available.len()
    };

    let all_formatted = if limits.warning_mode == WarningMode::Full {
        None
    } else {
        Some(format_warnings_json(&warnings, limits.warning_mode)?)
    };
    let total_warnings = all_formatted
        .as_deref()
        .map_or(warnings.len(), <[serde_json::Value]>::len);

    struct BoundedFit {
        result: serde_json::Value,
        limits: OutputLimits,
        warning_count: usize,
    }

    enum ProbeOutcome {
        Fit(Box<BoundedFit>),
        BudgetTooSmall,
        MaxBytesTooSmall,
    }

    let probe = |count: usize| -> Result<ProbeOutcome, DocsightError> {
        let mut val = wrap_result(available[..count].to_vec())?;
        let mut text_truncated = false;
        if let Some(text_limit) = limits.text_limit {
            text_truncated = truncate_json_text_fields(&mut val, text_limit);
        }
        if let Some(ref select) = limits.select {
            validate_projection(&val, select)?;
            val = project_json(&val, select);
        }

        let next_offset = start_offset + count;
        let truncated = next_offset < total_items;
        let continuation_token =
            truncated.then(|| ContinuationToken::encode(command, next_offset, source.sha256()));

        let base_limits = |w_count: usize, warnings_truncated: bool| OutputLimits {
            truncated,
            text_truncated,
            warnings_truncated,
            continuation_token: continuation_token.clone(),
            total_items: Some(total_items),
            returned_items: Some(count),
            total_warnings: warnings_truncated.then_some(total_warnings),
            returned_warnings: warnings_truncated.then_some(w_count),
            projection: None,
            selected_fields: limits.select.clone(),
        };

        let Some(max_bytes) = limits.max_bytes else {
            let output_limits = base_limits(total_warnings, false);
            return match select_adaptive_projection(
                &doc_ref,
                &val,
                &warnings,
                all_formatted.as_deref(),
                &output_limits,
                limits,
            )? {
                Some((projected, projected_limits, _)) => {
                    Ok(ProbeOutcome::Fit(Box::new(BoundedFit {
                        result: projected.into_owned(),
                        limits: projected_limits,
                        warning_count: total_warnings,
                    })))
                }
                None => Ok(ProbeOutcome::BudgetTooSmall),
            };
        };

        let full_limits = base_limits(total_warnings, false);
        let Some((full_projected, full_projected_limits, full_len)) = select_adaptive_projection(
            &doc_ref,
            &val,
            &warnings,
            all_formatted.as_deref(),
            &full_limits,
            limits,
        )?
        else {
            return Ok(ProbeOutcome::BudgetTooSmall);
        };
        if full_len
            .unwrap_or(0)
            .checked_add(1)
            .is_some_and(|bytes| bytes <= max_bytes)
        {
            return Ok(ProbeOutcome::Fit(Box::new(BoundedFit {
                result: full_projected.into_owned(),
                limits: full_projected_limits,
                warning_count: total_warnings,
            })));
        }
        drop(full_projected);

        if total_warnings == 0 {
            return Ok(ProbeOutcome::MaxBytesTooSmall);
        }

        let mut winning_fit: Option<BoundedFit> = None;
        let mut saw_budget_failure = false;
        let fitted = if has_profile_switching_cap(limits) {
            let mut found = None;
            for w_count in (0..total_warnings).rev() {
                let output_limits = base_limits(w_count, true);
                let active_warnings = if limits.warning_mode == WarningMode::Full {
                    &warnings[..w_count]
                } else {
                    &warnings[..]
                };
                let active_formatted = all_formatted.as_deref().map(|all| &all[..w_count]);
                let Some((projected, projected_limits, encoded_len)) = select_adaptive_projection(
                    &doc_ref,
                    &val,
                    active_warnings,
                    active_formatted,
                    &output_limits,
                    limits,
                )?
                else {
                    saw_budget_failure = true;
                    break;
                };
                if encoded_len
                    .unwrap_or(0)
                    .checked_add(1)
                    .is_some_and(|bytes| bytes <= max_bytes)
                {
                    winning_fit = Some(BoundedFit {
                        result: projected.into_owned(),
                        limits: projected_limits,
                        warning_count: w_count,
                    });
                    found = Some(w_count);
                    break;
                }
            }
            found
        } else {
            fit_warning_count(total_warnings, |w_count, w_truncated| {
                if !w_truncated {
                    return Ok(false);
                }
                let output_limits = base_limits(w_count, true);
                let active_warnings = if limits.warning_mode == WarningMode::Full {
                    &warnings[..w_count]
                } else {
                    &warnings[..]
                };
                let active_formatted = all_formatted.as_deref().map(|all| &all[..w_count]);
                let Some((projected, projected_limits, encoded_len)) = select_adaptive_projection(
                    &doc_ref,
                    &val,
                    active_warnings,
                    active_formatted,
                    &output_limits,
                    limits,
                )?
                else {
                    saw_budget_failure = true;
                    return Ok(false);
                };
                let fits = encoded_len
                    .unwrap_or(0)
                    .checked_add(1)
                    .is_some_and(|bytes| bytes <= max_bytes);
                if fits {
                    winning_fit = Some(BoundedFit {
                        result: projected.into_owned(),
                        limits: projected_limits,
                        warning_count: w_count,
                    });
                }
                Ok(fits)
            })?
        };

        if let Some(best_w) = fitted
            && let Some(mut fit) = winning_fit
        {
            if fit.warning_count != best_w {
                let output_limits = base_limits(best_w, best_w < total_warnings);
                let active_warnings = if limits.warning_mode == WarningMode::Full {
                    &warnings[..best_w]
                } else {
                    &warnings[..]
                };
                let active_formatted = all_formatted.as_deref().map(|all| &all[..best_w]);
                let Some((projected, projected_limits, _)) = select_adaptive_projection(
                    &doc_ref,
                    &val,
                    active_warnings,
                    active_formatted,
                    &output_limits,
                    limits,
                )?
                else {
                    return Ok(ProbeOutcome::BudgetTooSmall);
                };
                fit = BoundedFit {
                    result: projected.into_owned(),
                    limits: projected_limits,
                    warning_count: best_w,
                };
            }
            return Ok(ProbeOutcome::Fit(Box::new(fit)));
        }
        if saw_budget_failure {
            Ok(ProbeOutcome::BudgetTooSmall)
        } else {
            Ok(ProbeOutcome::MaxBytesTooSmall)
        }
    };

    let max_bytes_error = |max_bytes: usize| DocsightError::InvalidArgument {
        message: format!(
            "--max-bytes {max_bytes} is smaller than the minimum agent envelope; increase the cap or use --select to reduce the payload"
        ),
    };

    let fit = match probe(max_count)? {
        ProbeOutcome::Fit(fit) => fit,
        ProbeOutcome::BudgetTooSmall if max_count <= 1 => {
            return Err(budget_too_small_error(limits));
        }
        ProbeOutcome::MaxBytesTooSmall if max_count == 0 => {
            return Err(max_bytes_error(limits.max_bytes.unwrap_or(0)));
        }
        ProbeOutcome::MaxBytesTooSmall if max_count == 1 => match probe(0)? {
            ProbeOutcome::Fit(fit) => fit,
            ProbeOutcome::BudgetTooSmall => return Err(budget_too_small_error(limits)),
            ProbeOutcome::MaxBytesTooSmall => {
                return Err(max_bytes_error(limits.max_bytes.unwrap_or(0)));
            }
        },
        ProbeOutcome::BudgetTooSmall | ProbeOutcome::MaxBytesTooSmall
            if has_profile_switching_cap(limits) =>
        {
            let mut found = None;
            for count in (0..max_count).rev() {
                match probe(count)? {
                    ProbeOutcome::Fit(fit) => {
                        found = Some(fit);
                        break;
                    }
                    ProbeOutcome::BudgetTooSmall if count <= 1 => {
                        return Err(budget_too_small_error(limits));
                    }
                    ProbeOutcome::MaxBytesTooSmall if count == 0 => {
                        return Err(max_bytes_error(limits.max_bytes.unwrap_or(0)));
                    }
                    ProbeOutcome::BudgetTooSmall | ProbeOutcome::MaxBytesTooSmall => {}
                }
            }
            found.ok_or_else(|| max_bytes_error(limits.max_bytes.unwrap_or(0)))?
        }
        ProbeOutcome::BudgetTooSmall | ProbeOutcome::MaxBytesTooSmall => {
            let mut best = match probe(1)? {
                ProbeOutcome::Fit(fit) => fit,
                ProbeOutcome::BudgetTooSmall => return Err(budget_too_small_error(limits)),
                ProbeOutcome::MaxBytesTooSmall => match probe(0)? {
                    ProbeOutcome::Fit(fit) => fit,
                    ProbeOutcome::BudgetTooSmall => return Err(budget_too_small_error(limits)),
                    ProbeOutcome::MaxBytesTooSmall => {
                        return Err(max_bytes_error(limits.max_bytes.unwrap_or(0)));
                    }
                },
            };
            let mut lo = 1_usize;
            let mut hi = max_count - 1;
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                match probe(mid)? {
                    ProbeOutcome::Fit(fit) => {
                        best = fit;
                        lo = mid;
                    }
                    ProbeOutcome::BudgetTooSmall | ProbeOutcome::MaxBytesTooSmall => {
                        hi = mid - 1;
                    }
                }
            }
            best
        }
    };
    let selected_warnings = if limits.warning_mode == WarningMode::Full {
        warnings[..fit.warning_count].to_vec()
    } else {
        warnings
    };
    Ok(AgentEnvelope::with_limits(
        source,
        fit.result,
        selected_warnings,
        fit.limits,
    ))
}

#[derive(Serialize)]
struct NdjsonMetaLine<'a> {
    seq: u64,
    #[serde(rename = "type")]
    kind: &'static str,
    schema: &'static str,
    engine: &'static str,
    document: &'a DocumentReference,
}

#[derive(Serialize)]
struct NdjsonPageLine {
    seq: u64,
    #[serde(rename = "type")]
    kind: &'static str,
    page: u32,
}

#[derive(Serialize)]
struct NdjsonWarningLine<'a, T: Serialize> {
    seq: u64,
    #[serde(rename = "type")]
    kind: &'static str,
    diagnostic: &'a T,
}

#[derive(Serialize)]
struct NdjsonDoneLine<'a> {
    seq: u64,
    #[serde(rename = "type")]
    kind: &'static str,
    limits: &'a OutputLimits,
}

#[derive(Serialize)]
struct NdjsonItemLine<'a, T: Serialize> {
    seq: u64,
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(flatten)]
    payload: &'a T,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct DoneReserveKey {
    text_truncated: bool,
    warnings_seen_log10: Option<u32>,
}

pub struct NdjsonWriter<W: Write> {
    writer: BufWriter<W>,
    scratch: Vec<u8>,
    seq: u64,
    limits: QueryLimits,
    command: String,
    sha256: String,
    bytes_written: usize,
    items_emitted: usize,
    truncated: bool,
    continuation_start: usize,
    skipped_items: usize,
    next_item_offset: usize,
    total_items: usize,
    text_truncated: bool,
    warnings_seen: usize,
    warnings_emitted: usize,
    page_end_reserve: Option<usize>,
    cached_done: Option<(DoneReserveKey, usize)>,
}

impl<W: Write> NdjsonWriter<W> {
    pub fn new(
        writer: W,
        limits: QueryLimits,
        command: String,
        sha256: String,
        total_items: usize,
    ) -> Result<Self, DocsightError> {
        let command = format!("ndjson-{command}");
        let continuation_start = if let Some(ref token) = limits.continue_token {
            ContinuationToken::decode(token, &command, &sha256)?
        } else {
            0
        };
        validate_continuation_offset(
            limits.continue_token.as_deref(),
            continuation_start,
            total_items,
        )?;

        Ok(Self {
            writer: BufWriter::with_capacity(NDJSON_BUFFER_BYTES, writer),
            scratch: Vec::new(),
            seq: 0,
            limits,
            command,
            sha256,
            bytes_written: 0,
            items_emitted: 0,
            truncated: false,
            continuation_start,
            skipped_items: 0,
            next_item_offset: continuation_start,
            total_items,
            text_truncated: false,
            warnings_seen: 0,
            warnings_emitted: 0,
            page_end_reserve: None,
            cached_done: None,
        })
    }

    pub fn continuation_start(&self) -> usize {
        self.continuation_start
    }

    pub fn skip_item(&mut self) -> Result<(), DocsightError> {
        if self.skipped_items >= self.continuation_start {
            return Err(DocsightError::MalformedDocument {
                message: "NDJSON skipped item count exceeds continuation offset".to_owned(),
            });
        }
        self.skipped_items += 1;
        Ok(())
    }

    fn serialize_into_scratch<T: Serialize>(&mut self, val: &T) -> Result<usize, DocsightError> {
        self.scratch.clear();
        serde_json::to_writer(&mut self.scratch, val).map_err(|e| {
            DocsightError::MalformedDocument {
                message: e.to_string(),
            }
        })?;
        Ok(self.scratch.len() + 1)
    }

    fn write_scratch_line(&mut self) -> Result<(), DocsightError> {
        let bytes = self.scratch.len() + 1;
        self.writer
            .write_all(&self.scratch)
            .and_then(|_| self.writer.write_all(b"\n"))
            .map_err(|e| DocsightError::Io {
                path: PathBuf::from("stdout"),
                source: e,
            })?;
        self.bytes_written += bytes;
        Ok(())
    }

    fn maximum_done_bytes(&mut self) -> Result<usize, DocsightError> {
        let key = DoneReserveKey {
            text_truncated: self.text_truncated,
            warnings_seen_log10: self.warnings_seen.checked_ilog10(),
        };
        if let Some((cached_key, cached_bytes)) = self.cached_done
            && cached_key == key
        {
            return Ok(cached_bytes);
        }
        let continuation_token = if self.total_items > 0 {
            Some(ContinuationToken::encode(
                &self.command,
                self.total_items.saturating_sub(1),
                &self.sha256,
            ))
        } else {
            None
        };
        let limits = OutputLimits {
            truncated: self.total_items > 0,
            text_truncated: self.text_truncated,
            warnings_truncated: false,
            continuation_token: continuation_token.clone(),
            total_items: Some(self.total_items),
            returned_items: Some(self.total_items),
            total_warnings: None,
            returned_warnings: None,
            projection: None,
            selected_fields: self.limits.select.clone(),
        };
        let line = NdjsonDoneLine {
            seq: u64::MAX,
            kind: "done",
            limits: &limits,
        };
        let warning_limits = OutputLimits {
            truncated: true,
            text_truncated: self.text_truncated,
            warnings_truncated: true,
            continuation_token,
            total_items: Some(self.total_items),
            returned_items: Some(self.total_items),
            total_warnings: Some(self.warnings_seen),
            returned_warnings: Some(self.warnings_seen),
            projection: None,
            selected_fields: self.limits.select.clone(),
        };
        let warning_line = NdjsonDoneLine {
            seq: u64::MAX,
            kind: "done",
            limits: &warning_limits,
        };
        let max_bytes = serialized_json_len(&line)?
            .saturating_add(1)
            .max(serialized_json_len(&warning_line)?.saturating_add(1));
        self.cached_done = Some((key, max_bytes));
        Ok(max_bytes)
    }

    fn fits(
        &mut self,
        additional_bytes: usize,
        additional_reserve: usize,
    ) -> Result<bool, DocsightError> {
        let Some(max_bytes) = self.limits.max_bytes else {
            return Ok(true);
        };
        let reserved = self.page_end_reserve.unwrap_or(0);
        let done = self.maximum_done_bytes()?;
        let required = self
            .bytes_written
            .checked_add(additional_bytes)
            .and_then(|value| value.checked_add(additional_reserve))
            .and_then(|value| value.checked_add(reserved))
            .and_then(|value| value.checked_add(done))
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "NDJSON output bytes".to_owned(),
                limit: max_bytes as u64,
            })?;
        Ok(required <= max_bytes)
    }

    fn write_required_scratch(&mut self, line_bytes: usize) -> Result<(), DocsightError> {
        if !self.fits(line_bytes, 0)? {
            let max_bytes = self.limits.max_bytes.unwrap_or(0);
            return Err(DocsightError::InvalidArgument {
                message: format!(
                    "--max-bytes {max_bytes} is smaller than the minimum NDJSON envelope"
                ),
            });
        }
        self.write_scratch_line()
    }

    fn write_optional_scratch(&mut self, line_bytes: usize) -> Result<bool, DocsightError> {
        if !self.fits(line_bytes, 0)? {
            self.truncated = true;
            return Ok(false);
        }
        self.write_scratch_line()?;
        Ok(true)
    }

    pub fn write_meta(&mut self, doc_ref: &DocumentReference) -> Result<(), DocsightError> {
        self.seq += 1;
        let line = NdjsonMetaLine {
            seq: self.seq,
            kind: "meta",
            schema: AGENT_SCHEMA,
            engine: env!("CARGO_PKG_VERSION"),
            document: doc_ref,
        };
        let line_bytes = self.serialize_into_scratch(&line)?;
        self.write_required_scratch(line_bytes)
    }

    pub fn write_page_begin(&mut self, page: u32) -> Result<bool, DocsightError> {
        if self.page_end_reserve.is_some() {
            return Err(DocsightError::MalformedDocument {
                message: "NDJSON page boundary is already open".to_owned(),
            });
        }
        let begin_seq = self.seq.saturating_add(1);
        let line = NdjsonPageLine {
            seq: begin_seq,
            kind: "page.begin",
            page,
        };
        let end = NdjsonPageLine {
            seq: u64::MAX,
            kind: "page.end",
            page,
        };
        let begin_bytes = self.serialize_into_scratch(&line)?;
        let end_reserve = serialized_json_len(&end)?.saturating_add(1);
        if !self.fits(begin_bytes, end_reserve)? {
            self.truncated = true;
            return Ok(false);
        }
        self.seq = begin_seq;
        self.write_scratch_line()?;
        self.page_end_reserve = Some(end_reserve);
        Ok(true)
    }

    pub fn write_page_end(&mut self, page: u32) -> Result<bool, DocsightError> {
        let Some(reserved) = self.page_end_reserve.take() else {
            return Err(DocsightError::MalformedDocument {
                message: "NDJSON page end has no matching page begin".to_owned(),
            });
        };
        self.seq += 1;
        let line = NdjsonPageLine {
            seq: self.seq,
            kind: "page.end",
            page,
        };
        let line_bytes = self.serialize_into_scratch(&line)?;
        if line_bytes > reserved {
            return Err(DocsightError::ResourceLimit {
                resource: "NDJSON page boundary bytes".to_owned(),
                limit: reserved as u64,
            });
        }
        self.write_scratch_line()?;
        Ok(true)
    }

    /// Writes the consolidated form of `warnings`, so a condition that affects many objects is
    /// one record with an occurrence count.
    pub fn write_warnings(&mut self, warnings: &[Diagnostic]) -> Result<(), DocsightError> {
        if self.limits.warning_mode == WarningMode::Full {
            for warning in consolidate_warnings(warnings.to_vec()) {
                self.write_warning(&warning)?;
            }
            return Ok(());
        }
        for formatted in format_warnings_json(warnings, self.limits.warning_mode)? {
            self.write_formatted_warning(&formatted)?;
        }
        Ok(())
    }

    fn write_formatted_warning(&mut self, diag: &serde_json::Value) -> Result<bool, DocsightError> {
        self.warnings_seen += 1;
        let seq = self.seq.saturating_add(1);
        let line = NdjsonWarningLine {
            seq,
            kind: "warning",
            diagnostic: diag,
        };
        let line_bytes = self.serialize_into_scratch(&line)?;
        if self.write_optional_scratch(line_bytes)? {
            self.seq = seq;
            self.warnings_emitted += 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn write_warning(&mut self, diag: &Diagnostic) -> Result<bool, DocsightError> {
        self.warnings_seen += 1;
        let seq = self.seq.saturating_add(1);
        let line = NdjsonWarningLine {
            seq,
            kind: "warning",
            diagnostic: diag,
        };
        let line_bytes = self.serialize_into_scratch(&line)?;
        if self.write_optional_scratch(line_bytes)? {
            self.seq = seq;
            self.warnings_emitted += 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn write_serializable_item<T: Serialize>(
        &mut self,
        item_type: &str,
        data: &T,
    ) -> Result<bool, DocsightError> {
        if self.truncated {
            return Ok(false);
        }
        if let Some(max_items) = self.limits.max_items
            && self.items_emitted >= max_items
        {
            self.truncated = true;
            return Ok(false);
        }
        if self.skipped_items < self.continuation_start {
            self.skipped_items += 1;
            return Ok(true);
        }
        if self.next_item_offset >= self.total_items {
            return Err(DocsightError::MalformedDocument {
                message: "NDJSON item count exceeds the declared total".to_owned(),
            });
        }
        if self.limits.select.is_some() || self.limits.text_limit.is_some() {
            let value =
                serde_json::to_value(data).map_err(|e| DocsightError::MalformedDocument {
                    message: e.to_string(),
                })?;
            return self.write_item(item_type, &value);
        }
        let seq = self.seq.saturating_add(1);
        let line = NdjsonItemLine {
            seq,
            kind: item_type,
            payload: data,
        };
        let line_bytes = self.serialize_into_scratch(&line)?;
        if !self.fits(line_bytes, 0)? {
            self.truncated = true;
            return Ok(false);
        }
        self.write_scratch_line()?;
        self.seq = seq;
        self.items_emitted += 1;
        self.next_item_offset += 1;
        Ok(true)
    }

    pub fn write_item(
        &mut self,
        item_type: &str,
        data: &serde_json::Value,
    ) -> Result<bool, DocsightError> {
        if self.truncated {
            return Ok(false);
        }

        if let Some(max_items) = self.limits.max_items
            && self.items_emitted >= max_items
        {
            self.truncated = true;
            return Ok(false);
        }

        if self.skipped_items < self.continuation_start {
            self.skipped_items += 1;
            return Ok(true);
        }
        if self.next_item_offset >= self.total_items {
            return Err(DocsightError::MalformedDocument {
                message: "NDJSON item count exceeds the declared total".to_owned(),
            });
        }

        let mut projected = if let Some(ref fields) = self.limits.select {
            validate_projection(data, fields)?;
            project_json(data, fields)
        } else {
            data.clone()
        };

        if let Some(text_limit) = self.limits.text_limit {
            self.text_truncated =
                truncate_json_text_fields(&mut projected, text_limit) || self.text_truncated;
        }

        let obj = match projected {
            serde_json::Value::Object(map) => map,
            other => {
                let mut map = serde_json::Map::new();
                map.insert("value".to_owned(), other);
                map
            }
        };

        let seq = self.seq.saturating_add(1);
        let mut ordered_obj = serde_json::Map::with_capacity(obj.len() + 2);
        ordered_obj.insert("seq".to_owned(), serde_json::json!(seq));
        ordered_obj.insert("type".to_owned(), serde_json::json!(item_type));
        for (k, v) in obj {
            ordered_obj.insert(k, v);
        }

        let line_val = serde_json::Value::Object(ordered_obj);
        let line_bytes = self.serialize_into_scratch(&line_val)?;

        if !self.fits(line_bytes, 0)? {
            self.truncated = true;
            return Ok(false);
        }

        self.write_scratch_line()?;

        self.seq = seq;
        self.items_emitted += 1;
        self.next_item_offset += 1;

        Ok(true)
    }

    pub fn finish(mut self) -> Result<OutputLimits, DocsightError> {
        if self.page_end_reserve.is_some() {
            return Err(DocsightError::MalformedDocument {
                message: "NDJSON stream ended with an open page boundary".to_owned(),
            });
        }
        let truncated = self.truncated || self.next_item_offset < self.total_items;
        let continuation_token = if truncated && self.next_item_offset < self.total_items {
            Some(ContinuationToken::encode(
                &self.command,
                self.next_item_offset,
                &self.sha256,
            ))
        } else {
            None
        };

        self.seq += 1;
        let limits = OutputLimits {
            truncated,
            text_truncated: self.text_truncated,
            warnings_truncated: self.warnings_emitted < self.warnings_seen,
            continuation_token,
            total_items: Some(self.total_items),
            returned_items: Some(self.items_emitted),
            total_warnings: (self.warnings_emitted < self.warnings_seen)
                .then_some(self.warnings_seen),
            returned_warnings: (self.warnings_emitted < self.warnings_seen)
                .then_some(self.warnings_emitted),
            projection: None,
            selected_fields: self.limits.select.clone(),
        };
        let line = NdjsonDoneLine {
            seq: self.seq,
            kind: "done",
            limits: &limits,
        };
        let line_bytes = self.serialize_into_scratch(&line)?;
        if let Some(max_bytes) = self.limits.max_bytes {
            let projected = self.bytes_written.checked_add(line_bytes).ok_or_else(|| {
                DocsightError::ResourceLimit {
                    resource: "NDJSON output bytes".to_owned(),
                    limit: max_bytes as u64,
                }
            })?;
            if projected > max_bytes {
                return Err(DocsightError::ResourceLimit {
                    resource: "NDJSON output bytes".to_owned(),
                    limit: max_bytes as u64,
                });
            }
        }
        self.write_scratch_line()?;
        self.writer.flush().map_err(|e| DocsightError::Io {
            path: PathBuf::from("stdout"),
            source: e,
        })?;
        Ok(limits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use docsight_core::DocumentSource;
    use serde::Serialize;

    fn diagnostic(
        code: &str,
        message: &str,
        page: Option<u32>,
        object: Option<&str>,
    ) -> Diagnostic {
        let mut diagnostic = Diagnostic::warning(code, message.to_owned(), "effect");
        diagnostic.page = page;
        diagnostic.object = object.and_then(|value| docsight_core::ObjectId::from_raw(value).ok());
        diagnostic
    }

    type WarningSummary<'a> = (&'a str, Option<u32>, Option<u32>, Option<&'a str>);

    #[test]
    fn identical_diagnostics_are_merged_with_an_occurrence_count() {
        let warnings = vec![
            diagnostic(
                "PDF_EXTGSTATE_IGNORED",
                "page 1 entry OP",
                Some(1),
                Some("p_a"),
            ),
            diagnostic("PDF_FONT_OUTLINE_MISSING", "page 1 font", Some(1), None),
            diagnostic(
                "PDF_EXTGSTATE_IGNORED",
                "page 1 entry OP",
                Some(1),
                Some("p_b"),
            ),
            diagnostic(
                "PDF_EXTGSTATE_IGNORED",
                "page 2 entry OP",
                Some(2),
                Some("p_c"),
            ),
            diagnostic(
                "PDF_EXTGSTATE_IGNORED",
                "page 1 entry OP",
                Some(1),
                Some("p_d"),
            ),
            diagnostic("DOCX_LAYOUT_PAGINATED", "font", None, Some("h_1")),
            diagnostic("DOCX_LAYOUT_PAGINATED", "font", None, Some("h_1")),
        ];
        let merged = consolidate_warnings(warnings);
        let summary: Vec<WarningSummary<'_>> = merged
            .iter()
            .map(|warning| {
                (
                    warning.code.as_str(),
                    warning.page,
                    warning.occurrences,
                    warning.object.as_ref().map(|id| id.as_str()),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("PDF_EXTGSTATE_IGNORED", Some(1), Some(3), None),
                ("PDF_FONT_OUTLINE_MISSING", Some(1), None, None),
                ("PDF_EXTGSTATE_IGNORED", Some(2), None, Some("p_c")),
                ("DOCX_LAYOUT_PAGINATED", None, Some(2), Some("h_1")),
            ]
        );
        assert_eq!(consolidate_warnings(merged.clone()), merged);
        let mut split = merged.clone();
        split.extend(merged.clone());
        assert_eq!(consolidate_warnings(split)[0].occurrences, Some(6));
    }

    #[derive(Clone, Serialize)]
    struct ResultValue {
        pages: u32,
    }

    #[derive(Clone, Serialize)]
    struct TestItem {
        id: String,
        text: String,
    }

    #[test]
    fn serializes_fields_in_contract_order() -> Result<(), Box<dyn std::error::Error>> {
        let source = DocumentSource::from_bytes(b"%PDF-1.7\n".to_vec())?;
        let envelope = AgentEnvelope::complete(&source, ResultValue { pages: 1 });
        let json = serde_json::to_string(&envelope)?;
        assert!(json.starts_with(&format!("{{\"schema\":\"{AGENT_SCHEMA}\",\"engine\":")));
        assert!(json.contains("\"limits\":{\"truncated\":false,\"continuation_token\":null}"));
        Ok(())
    }

    #[test]
    fn source_errors_remain_typed() {
        let result = DocumentSource::from_bytes(Vec::new());
        assert!(matches!(result, Err(DocsightError::UnsupportedFormat)));
    }

    #[test]
    fn continuation_token_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let token = ContinuationToken::encode("outline", 42, digest);
        let offset = ContinuationToken::decode(&token, "outline", digest)?;
        assert_eq!(offset, 42);

        let mismatch_cmd = ContinuationToken::decode(&token, "page", digest);
        assert!(mismatch_cmd.is_err());

        let mismatch_sha = ContinuationToken::decode(&token, "outline", "ffffffffffffffff");
        assert!(mismatch_sha.is_err());
        Ok(())
    }

    #[test]
    fn query_limits_apply_max_items_and_continuation() -> Result<(), Box<dyn std::error::Error>> {
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let items = vec![
            TestItem {
                id: "1".into(),
                text: "one".into(),
            },
            TestItem {
                id: "2".into(),
                text: "two".into(),
            },
            TestItem {
                id: "3".into(),
                text: "three".into(),
            },
        ];
        let limits = QueryLimits {
            max_items: Some(2),
            ..Default::default()
        };
        let (selected, out_limits) = apply_collection_limits(&items, &limits, "test", digest)?;
        assert_eq!(selected.len(), 2);
        assert!(out_limits.truncated);
        assert!(out_limits.continuation_token.is_some());

        let resume_limits = QueryLimits {
            continue_token: out_limits.continuation_token,
            max_items: Some(2),
            ..Default::default()
        };
        let (resumed, final_limits) =
            apply_collection_limits(&items, &resume_limits, "test", digest)?;
        assert_eq!(resumed.len(), 1);
        assert!(!final_limits.truncated);
        assert!(final_limits.continuation_token.is_none());
        Ok(())
    }

    #[test]
    fn ndjson_stream_emits_sequential_valid_records() -> Result<(), Box<dyn std::error::Error>> {
        let mut buf = Vec::new();
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_owned();
        let limits = QueryLimits {
            max_items: Some(1),
            ..Default::default()
        };
        let mut writer = NdjsonWriter::new(&mut buf, limits, "outline".into(), digest, 2)?;
        let doc_ref = DocumentReference {
            id: "doc_123".into(),
            sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
        };
        writer.write_meta(&doc_ref)?;
        let item1 = serde_json::json!({"id": "h_1", "text": "Long title text here"});
        let item2 = serde_json::json!({"id": "h_2", "text": "Second title"});
        assert!(writer.write_item("heading", &item1)?);
        assert!(!writer.write_item("heading", &item2)?);
        let out_limits = writer.finish()?;
        assert!(out_limits.truncated);

        let lines: Vec<&str> = std::str::from_utf8(&buf)?.lines().collect();
        assert_eq!(lines.len(), 3);
        let line1: serde_json::Value = serde_json::from_str(lines[0])?;
        assert_eq!(line1["seq"], 1);
        assert_eq!(line1["type"], "meta");
        let line2: serde_json::Value = serde_json::from_str(lines[1])?;
        assert_eq!(line2["seq"], 2);
        assert_eq!(line2["type"], "heading");
        let line3: serde_json::Value = serde_json::from_str(lines[2])?;
        assert_eq!(line3["seq"], 3);
        assert_eq!(line3["type"], "done");
        assert_eq!(line3["limits"]["truncated"], true);

        Ok(())
    }

    #[test]
    fn ndjson_resume_skips_the_consumed_prefix() -> Result<(), Box<dyn std::error::Error>> {
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let doc_ref = DocumentReference {
            id: "doc_123".into(),
            sha256: digest.into(),
        };
        let mut first = Vec::new();
        let mut writer = NdjsonWriter::new(
            &mut first,
            QueryLimits {
                max_items: Some(1),
                ..Default::default()
            },
            "outline".into(),
            digest.into(),
            3,
        )?;
        writer.write_meta(&doc_ref)?;
        assert!(writer.write_item("heading", &serde_json::json!({"id": "h_1"}))?);
        assert!(!writer.write_item("heading", &serde_json::json!({"id": "h_2"}))?);
        let token = writer
            .finish()?
            .continuation_token
            .ok_or("continuation token")?;

        let mut resumed = Vec::new();
        let mut writer = NdjsonWriter::new(
            &mut resumed,
            QueryLimits {
                continue_token: Some(token),
                ..Default::default()
            },
            "outline".into(),
            digest.into(),
            3,
        )?;
        writer.write_meta(&doc_ref)?;
        assert!(writer.write_item("heading", &serde_json::json!({"id": "h_1"}))?);
        assert!(writer.write_item("heading", &serde_json::json!({"id": "h_2"}))?);
        assert!(writer.write_item("heading", &serde_json::json!({"id": "h_3"}))?);
        let limits = writer.finish()?;
        assert!(!limits.truncated);

        let records = std::str::from_utf8(&resumed)?
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<Result<Vec<_>, _>>()?;
        let item_ids = records
            .iter()
            .filter(|record| record["type"] == "heading")
            .filter_map(|record| record["id"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(item_ids, ["h_2", "h_3"]);
        Ok(())
    }

    #[test]
    fn ndjson_rejects_terminal_offsets_and_open_page_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let token = ContinuationToken::encode("outline", 1, digest);
        let mut bytes = Vec::new();
        let writer = NdjsonWriter::new(
            &mut bytes,
            QueryLimits {
                continue_token: Some(token),
                ..Default::default()
            },
            "outline".into(),
            digest.into(),
            1,
        );
        assert!(matches!(writer, Err(DocsightError::InvalidArgument { .. })));

        let mut page_bytes = Vec::new();
        let mut writer = NdjsonWriter::new(
            &mut page_bytes,
            QueryLimits::default(),
            "page".into(),
            digest.into(),
            1,
        )?;
        assert!(writer.write_page_begin(1)?);
        assert!(matches!(
            writer.finish(),
            Err(DocsightError::MalformedDocument { .. })
        ));
        Ok(())
    }

    #[test]
    fn field_projection_and_text_limit() {
        let data = serde_json::json!({
            "id": "item_1",
            "text": "Extremely long text that should be capped",
            "score": 42
        });
        let projected = project_json(&data, &["id".into(), "text".into()]);
        assert!(projected.get("id").is_some());
        assert!(projected.get("text").is_some());
        assert!(projected.get("score").is_none());

        let mut projected_copy = projected.clone();
        let truncated = truncate_json_text_fields(&mut projected_copy, 9);
        assert_eq!(projected_copy["text"], "Extremely");
        assert!(truncated);
        assert_eq!(projected_copy["id"], "item_1");
    }

    fn projection_fixture() -> serde_json::Value {
        serde_json::json!({
            "status": "resolved",
            "selection": {
                "mode": "find",
                "chosen_object": "tbl_1",
                "matched_range": {"start_char": 0, "end_char": 5, "text": "table"},
                "reasons": [{"code": "direct_text", "score": 1.0}]
            },
            "context": {
                "target": {
                    "id": "tbl_1",
                    "kind": "table",
                    "page": 1,
                    "z_index": 0,
                    "reading_order": 1,
                    "source": "/document/table[1]",
                    "confidence": 1.0,
                    "text_snippet": "x".repeat(240),
                    "text_truncated": false
                },
                "containers": {"section_status": "exact"},
                "heading": {"object": {"id": "h_1", "kind": "heading"}},
                "neighbors": [{"object": {"id": "p_1", "kind": "paragraph"}}],
                "related": [{"object": {"id": "p_2", "kind": "paragraph"}}],
                "content": {"type": "table", "text": "y".repeat(8_000)},
                "geometry": {"available": true},
                "fidelity": {"available": true},
                "provenance": {"source_path": "/document/table[1]"}
            },
            "total_candidates": 1,
            "candidates": []
        })
    }

    #[test]
    fn projection_profiles_expose_every_omitted_evidence_class()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = DocumentSource::from_bytes(b"%PDF-1.7\n".to_vec())?;
        let compact = adaptive_agent_envelope(
            &source,
            projection_fixture(),
            Vec::new(),
            OutputLimits::default(),
            &QueryLimits {
                budget_profile: Some(ProjectionProfile::Compact),
                ..Default::default()
            },
        )?;
        let context = compact.result["context"].as_object().ok_or("context")?;
        assert!(context.get("heading").is_some());
        assert!(context.get("content").is_none());
        assert!(context.get("neighbors").is_none());
        assert!(context.get("geometry").is_none());
        assert!(context.get("fidelity").is_none());
        assert!(context.get("provenance").is_none());
        assert!(compact.result["selection"]["reasons"] == serde_json::json!([]));
        assert!(compact.result["selection"].get("matched_range").is_none());
        let projection = compact.limits.projection.ok_or("projection")?;
        assert_eq!(projection.selected_profile, ProjectionProfile::Compact);
        assert!(
            projection
                .omitted_evidence
                .contains(&ProjectionOmission::FullContent)
        );
        assert!(
            projection
                .omitted_evidence
                .contains(&ProjectionOmission::RankingComponents)
        );
        assert!(compact.limits.text_truncated);
        Ok(())
    }

    #[test]
    fn adaptive_budget_selects_the_richest_profile_that_fits()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = DocumentSource::from_bytes(b"%PDF-1.7\n".to_vec())?;
        let balanced = adaptive_agent_envelope(
            &source,
            projection_fixture(),
            Vec::new(),
            OutputLimits::default(),
            &QueryLimits {
                budget_profile: Some(ProjectionProfile::Balanced),
                ..Default::default()
            },
        )?;
        let balanced_bytes = serde_json::to_vec(&balanced)?
            .len()
            .checked_add(256)
            .ok_or("budget overflow")?;
        let adaptive = adaptive_agent_envelope(
            &source,
            projection_fixture(),
            Vec::new(),
            OutputLimits::default(),
            &QueryLimits {
                budget_bytes: Some(balanced_bytes),
                ..Default::default()
            },
        )?;
        let projection = adaptive.limits.projection.as_ref().ok_or("projection")?;
        assert!(projection.adaptive);
        assert_eq!(projection.budget_bytes, Some(balanced_bytes));
        assert_eq!(projection.selected_profile, ProjectionProfile::Balanced);
        assert!(serde_json::to_vec(&adaptive)?.len() < balanced_bytes);
        Ok(())
    }

    #[test]
    fn agent_error_envelope_formatting() {
        let err = DocsightError::ObjectNotFound {
            object: "tbl_1".into(),
        };
        let envelope = AgentErrorEnvelope::from_error(&err);
        assert_eq!(envelope.schema, AGENT_SCHEMA);
        assert_eq!(envelope.error.exit_code, 21);
        assert_eq!(envelope.error.code, "OBJECT_NOT_FOUND");
        assert_eq!(envelope.error.object.as_deref(), Some("tbl_1"));
        assert!(envelope.error.location.is_none());
    }

    #[test]
    fn warning_modes_preserve_counts_and_shrink_payloads() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut warnings = Vec::new();
        for index in 0..12_u32 {
            warnings.push(diagnostic(
                "PDF_EXTGSTATE_IGNORED",
                &format!("page {} entry OP_{index}", index + 1),
                Some(index + 1),
                Some(&format!("p_{index}")),
            ));
        }
        warnings.push(diagnostic(
            "DOCX_FONT_NORMALIZED",
            "normalized font metrics",
            Some(1),
            None,
        ));
        let mut repeated = diagnostic("PDF_EXTGSTATE_IGNORED", "merged entry", Some(20), None);
        repeated.occurrences = Some(5);
        warnings.push(repeated);

        let full = format_warnings_json(&warnings, WarningMode::Full)?;
        let summary = summarize_warnings(&warnings);
        let codes = warning_codes(&warnings);

        assert_eq!(summary.len(), 2);
        assert_eq!(summary[0].code, "DOCX_FONT_NORMALIZED");
        assert_eq!(summary[0].count, 1);
        assert_eq!(summary[1].code, "PDF_EXTGSTATE_IGNORED");
        assert_eq!(summary[1].count, 17);
        assert_eq!(summary[1].sample_page, Some(1));
        assert_eq!(
            summary[1].sample_object.as_ref().map(|id| id.as_str()),
            Some("p_0")
        );

        assert_eq!(codes.len(), 2);
        assert_eq!(codes[0].code, "DOCX_FONT_NORMALIZED");
        assert_eq!(codes[0].count, 1);
        assert_eq!(codes[1].code, "PDF_EXTGSTATE_IGNORED");
        assert_eq!(codes[1].count, 17);

        let full_bytes = serde_json::to_vec(&full)?.len();
        let summary_bytes = serde_json::to_vec(&summary)?.len();
        let codes_bytes = serde_json::to_vec(&codes)?.len();
        assert!(summary_bytes < full_bytes);
        assert!(codes_bytes < summary_bytes);

        let source = DocumentSource::from_bytes(b"%PDF-1.7\n".to_vec())?;
        let env = AgentEnvelope::with_warnings(&source, ResultValue { pages: 1 }, warnings);
        assert_eq!(
            encode_envelope(&env, WarningMode::Full)?,
            serde_json::to_vec(&env)?
        );
        Ok(())
    }

    #[test]
    fn agent_error_envelope_preserves_typed_location() {
        let err = DocsightError::MalformedDocumentAt {
            message: "invalid operands".to_owned(),
            location: ErrorLocation {
                page: Some(2),
                object: Some("7 0 R".to_owned()),
                operator: Some("Td".to_owned()),
                offset: Some(19),
            },
        };
        let envelope = AgentErrorEnvelope::from_error(&err);
        assert_eq!(envelope.error.exit_code, 11);
        assert_eq!(envelope.error.location, err.error_location().cloned());
    }

    fn linear_bounded_oracle(
        items: &[TestItem],
        limits: &QueryLimits,
        command: &str,
        source: &DocumentSource,
        warnings: &[Diagnostic],
    ) -> Result<AgentEnvelope<serde_json::Value>, DocsightError> {
        let warnings = consolidate_warnings(warnings.to_vec());
        let start_offset = if let Some(ref token) = limits.continue_token {
            ContinuationToken::decode(token, command, source.sha256())?
        } else {
            0
        };
        let total_items = items.len();
        validate_continuation_offset(limits.continue_token.as_deref(), start_offset, total_items)?;
        let available = if start_offset < total_items {
            &items[start_offset..]
        } else {
            &[]
        };
        let mut count = limits
            .max_items
            .map_or(available.len(), |max_items| available.len().min(max_items));
        'items: loop {
            let val = serde_json::json!({ "items": available[..count].to_vec() });
            let next_offset = start_offset + count;
            let truncated = next_offset < total_items;
            let continuation_token =
                truncated.then(|| ContinuationToken::encode(command, next_offset, source.sha256()));
            let mut selected_warnings = warnings.clone();
            let mut warnings_truncated = false;
            loop {
                let output_limits = OutputLimits {
                    truncated,
                    text_truncated: false,
                    warnings_truncated,
                    continuation_token: continuation_token.clone(),
                    total_items: Some(total_items),
                    returned_items: Some(count),
                    total_warnings: warnings_truncated.then_some(warnings.len()),
                    returned_warnings: warnings_truncated.then_some(selected_warnings.len()),
                    projection: None,
                    selected_fields: limits.select.clone(),
                };
                let envelope = AgentEnvelope::with_limits(
                    source,
                    val.clone(),
                    selected_warnings.clone(),
                    output_limits,
                );
                if let Some(max_bytes) = limits.max_bytes {
                    let encoded = serde_json::to_vec(&envelope).map_err(|error| {
                        DocsightError::MalformedDocument {
                            message: error.to_string(),
                        }
                    })?;
                    if encoded.len().saturating_add(1) > max_bytes {
                        if selected_warnings.pop().is_some() {
                            warnings_truncated = true;
                            continue;
                        }
                        if count > 0 {
                            count -= 1;
                            continue 'items;
                        }
                        return Err(DocsightError::InvalidArgument {
                            message: format!(
                                "--max-bytes {max_bytes} is smaller than the minimum agent envelope; increase the cap or use --select to reduce the payload"
                            ),
                        });
                    }
                }
                return Ok(envelope);
            }
        }
    }

    #[test]
    fn binary_search_max_bytes_matches_linear_oracle() -> Result<(), Box<dyn std::error::Error>> {
        let source = DocumentSource::from_bytes(b"%PDF-1.7\n".to_vec())?;
        let items: Vec<TestItem> = (0..200)
            .map(|index| TestItem {
                id: format!("item_{index}"),
                text: format!("entry payload {index}"),
            })
            .collect();
        let warnings: Vec<Diagnostic> = (0..8_u32)
            .map(|index| {
                diagnostic(
                    "PDF_EXTGSTATE_IGNORED",
                    &format!("warning entry {index}"),
                    Some(index + 1),
                    None,
                )
            })
            .collect();

        for len in [0_usize, 1, 2, 17, 200] {
            let slice = &items[..len];
            let full = apply_bounded_collection(
                slice,
                &QueryLimits::default(),
                "items",
                &source,
                warnings.clone(),
                |returned| Ok(serde_json::json!({ "items": returned })),
            )?;
            let full_bytes = serde_json::to_vec(&full)?.len() + 1;
            let mut caps = vec![full_bytes.saturating_sub(1), full_bytes, full_bytes + 1];
            if len >= 2 {
                let half = apply_bounded_collection(
                    slice,
                    &QueryLimits {
                        max_items: Some(len / 2),
                        ..Default::default()
                    },
                    "items",
                    &source,
                    warnings.clone(),
                    |returned| Ok(serde_json::json!({ "items": returned })),
                )?;
                let half_bytes = serde_json::to_vec(&half)?.len() + 1;
                caps.extend([half_bytes.saturating_sub(1), half_bytes, half_bytes + 1]);
            }
            for cap in caps {
                let limits = QueryLimits {
                    max_bytes: Some(cap),
                    ..Default::default()
                };
                let actual = apply_bounded_collection(
                    slice,
                    &limits,
                    "items",
                    &source,
                    warnings.clone(),
                    |returned| Ok(serde_json::json!({ "items": returned })),
                );
                let expected = linear_bounded_oracle(slice, &limits, "items", &source, &warnings);
                match (actual, expected) {
                    (Ok(actual), Ok(expected)) => {
                        let actual_bytes = serde_json::to_vec(&actual)?;
                        let expected_bytes = serde_json::to_vec(&expected)?;
                        assert!(actual_bytes.len() < cap);
                        assert_eq!(actual_bytes, expected_bytes);
                    }
                    (Err(_), Err(_)) => {}
                    (actual, expected) => {
                        return Err(format!(
                            "len={len} cap={cap} mismatch: actual={} expected={}",
                            actual.is_ok(),
                            expected.is_ok()
                        )
                        .into());
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn ndjson_writer_streams_with_skip_and_exact_done_reserve()
    -> Result<(), Box<dyn std::error::Error>> {
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let doc_ref = DocumentReference {
            id: "doc_123".into(),
            sha256: digest.into(),
        };
        let mut full_buf = Vec::new();
        let mut writer = NdjsonWriter::new(
            &mut full_buf,
            QueryLimits::default(),
            "text".into(),
            digest.into(),
            3,
        )?;
        writer.write_meta(&doc_ref)?;
        for index in 0..3 {
            let item = TestItem {
                id: format!("b_{index}"),
                text: format!("block {index}"),
            };
            assert!(writer.write_serializable_item("block", &item)?);
        }
        let limits = writer.finish()?;
        assert!(!limits.truncated);
        let full_text = std::str::from_utf8(&full_buf)?;
        let lines: Vec<&str> = full_text.lines().collect();
        assert_eq!(lines.len(), 5);

        let token = ContinuationToken::encode("ndjson-text", 1, digest);
        let mut resumed_buf = Vec::new();
        let mut resumed = NdjsonWriter::new(
            &mut resumed_buf,
            QueryLimits {
                continue_token: Some(token),
                max_items: Some(1),
                ..Default::default()
            },
            "text".into(),
            digest.into(),
            3,
        )?;
        resumed.write_meta(&doc_ref)?;
        resumed.skip_item()?;
        let item1 = TestItem {
            id: "b_1".into(),
            text: "block 1".into(),
        };
        assert!(resumed.write_serializable_item("block", &item1)?);
        let item2 = TestItem {
            id: "b_2".into(),
            text: "block 2".into(),
        };
        assert!(!resumed.write_serializable_item("block", &item2)?);
        let resumed_limits = resumed.finish()?;
        assert!(resumed_limits.truncated);
        assert_eq!(resumed_limits.returned_items, Some(1));
        let resumed_lines: Vec<serde_json::Value> = std::str::from_utf8(&resumed_buf)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(resumed_lines[1]["id"], "b_1");
        assert_eq!(resumed_lines[2]["type"], "done");
        assert_eq!(resumed_lines[2]["limits"]["total_items"], 3);
        assert_eq!(resumed_lines[2]["limits"]["returned_items"], 1);
        Ok(())
    }

    #[test]
    fn single_envelope_binary_search_matches_linear_oracle()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = DocumentSource::from_bytes(b"%PDF-1.7\n".to_vec())?;
        let payload = serde_json::json!({ "ok": true, "label": "single-result" });
        for warning_count in [0_usize, 1, 20] {
            let warnings: Vec<Diagnostic> = (0..warning_count)
                .map(|index| {
                    diagnostic(
                        "PDF_EXTGSTATE_IGNORED",
                        &format!("single warning {index}"),
                        Some(index as u32 + 1),
                        None,
                    )
                })
                .collect();
            let full = build_single_envelope_bytes(
                &source,
                &payload,
                &warnings,
                false,
                &QueryLimits::default(),
            )?;
            let mid_len = if warning_count > 1 {
                let mut mid_warnings = warnings.clone();
                mid_warnings.truncate(warning_count / 2);
                let mid_limits = OutputLimits {
                    warnings_truncated: true,
                    total_warnings: Some(warning_count),
                    returned_warnings: Some(warning_count / 2),
                    ..OutputLimits::default()
                };
                let env =
                    AgentEnvelope::with_limits(&source, payload.clone(), mid_warnings, mid_limits);
                serde_json::to_vec(&env)?.len() + 1
            } else {
                full.len()
            };
            for cap in [
                full.len().saturating_sub(1),
                full.len(),
                full.len() + 1,
                mid_len.saturating_sub(1),
                mid_len,
                mid_len + 1,
            ] {
                let limits = QueryLimits {
                    max_bytes: Some(cap),
                    ..Default::default()
                };
                let actual =
                    build_single_envelope_bytes(&source, &payload, &warnings, false, &limits);
                let mut expected: Option<Vec<u8>> = None;
                let mut selected = warnings.clone();
                let mut warnings_truncated = false;
                loop {
                    let out_limits = OutputLimits {
                        warnings_truncated,
                        total_warnings: warnings_truncated.then_some(warning_count),
                        returned_warnings: warnings_truncated.then_some(selected.len()),
                        ..OutputLimits::default()
                    };
                    let env = AgentEnvelope::with_limits(
                        &source,
                        payload.clone(),
                        selected.clone(),
                        out_limits,
                    );
                    let mut bytes = serde_json::to_vec(&env)?;
                    bytes.push(b'\n');
                    if bytes.len() <= cap {
                        expected = Some(bytes);
                        break;
                    }
                    if selected.pop().is_some() {
                        warnings_truncated = true;
                        continue;
                    }
                    break;
                }
                match (actual, expected) {
                    (Ok(actual), Some(expected)) => assert_eq!(actual, expected),
                    (Err(_), None) => {}
                    (actual, expected) => {
                        return Err(format!(
                            "warning_count={warning_count} cap={cap} mismatch: actual={} expected={}",
                            actual.is_ok(),
                            expected.is_some()
                        )
                        .into());
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn budget_and_smaller_max_bytes_matches_linear_oracle() -> Result<(), Box<dyn std::error::Error>>
    {
        let source = DocumentSource::from_bytes(b"%PDF-1.7\n".to_vec())?;
        let base = projection_fixture();
        let warnings: Vec<Diagnostic> = (0..12_u32)
            .map(|index| {
                diagnostic(
                    "PDF_EXTGSTATE_IGNORED",
                    &format!("warning detail {index} {}", "z".repeat(40)),
                    Some(index + 1),
                    None,
                )
            })
            .collect();
        let rich_zero = build_single_envelope_bytes(
            &source,
            &base,
            &[],
            false,
            &QueryLimits {
                budget_profile: Some(ProjectionProfile::Rich),
                ..Default::default()
            },
        )?;
        let balanced_six = build_single_envelope_bytes(
            &source,
            &base,
            &warnings[..6],
            false,
            &QueryLimits {
                budget_profile: Some(ProjectionProfile::Balanced),
                ..Default::default()
            },
        )?;
        let budget_bytes = rich_zero.len() + 250;
        let cap = balanced_six.len() + 120;
        assert!(cap < budget_bytes);
        assert!(rich_zero.len() > cap);
        let limits = QueryLimits {
            budget_bytes: Some(budget_bytes),
            max_bytes: Some(cap),
            ..Default::default()
        };
        let actual_single = build_single_envelope_bytes(&source, &base, &warnings, false, &limits)?;
        assert!(actual_single.len() <= cap);
        let actual_single_val: serde_json::Value = serde_json::from_slice(&actual_single)?;
        assert_ne!(
            actual_single_val["limits"]["projection"]["selected_profile"],
            "rich"
        );

        let mut expected_single: Option<Vec<u8>> = None;
        let mut selected = warnings.clone();
        let mut warnings_truncated = false;
        loop {
            let out_limits = OutputLimits {
                warnings_truncated,
                total_warnings: warnings_truncated.then_some(warnings.len()),
                returned_warnings: warnings_truncated.then_some(selected.len()),
                ..OutputLimits::default()
            };
            let env = adaptive_agent_envelope(
                &source,
                base.clone(),
                selected.clone(),
                out_limits,
                &limits,
            )?;
            let mut bytes = serde_json::to_vec(&env)?;
            bytes.push(b'\n');
            if bytes.len() <= cap {
                expected_single = Some(bytes);
                break;
            }
            if selected.pop().is_some() {
                warnings_truncated = true;
                continue;
            }
            break;
        }
        assert_eq!(Some(actual_single), expected_single);

        let items: Vec<serde_json::Value> = (0..8_usize)
            .map(|index| {
                serde_json::json!({
                    "id": format!("obj_{index}"),
                    "text_snippet": "x".repeat(1_000),
                    "relationships": [
                        {"role": "target", "id": format!("t_{index}")},
                        {"role": "neighbor", "id": format!("n_{index}")}
                    ]
                })
            })
            .collect();
        let collection_warnings = warnings[..4].to_vec();
        let wrap = |slice: Vec<serde_json::Value>| {
            Ok(serde_json::json!({
                "target": {"id": "root"},
                "scope_pages": [1],
                "objects": slice,
                "visual_references": [{"id": "vis_1"}]
            }))
        };
        let rich_two = apply_bounded_collection(
            &items[..2],
            &QueryLimits {
                budget_profile: Some(ProjectionProfile::Rich),
                ..Default::default()
            },
            "viewport",
            &source,
            Vec::new(),
            wrap,
        )?;
        let rich_two_len = serde_json::to_vec(&rich_two)?.len() + 1;
        let compact_four = apply_bounded_collection(
            &items[..4],
            &QueryLimits {
                budget_profile: Some(ProjectionProfile::Compact),
                ..Default::default()
            },
            "viewport",
            &source,
            collection_warnings[..2].to_vec(),
            wrap,
        )?;
        let collection_budget = rich_two_len + 200;
        let collection_cap = serde_json::to_vec(&compact_four)?.len() + 150;
        assert!(collection_cap < collection_budget);
        let collection_limits = QueryLimits {
            budget_bytes: Some(collection_budget),
            max_bytes: Some(collection_cap),
            ..Default::default()
        };
        let actual_collection = apply_bounded_collection(
            &items,
            &collection_limits,
            "viewport",
            &source,
            collection_warnings.clone(),
            wrap,
        )?;
        let actual_bytes = serde_json::to_vec(&actual_collection)?;
        assert!(actual_bytes.len() < collection_cap);

        let mut expected_collection = None;
        let mut count = items.len();
        'outer: loop {
            let val = wrap(items[..count].to_vec())?;
            let truncated = count < items.len();
            let continuation_token =
                truncated.then(|| ContinuationToken::encode("viewport", count, source.sha256()));
            let mut selected_warnings = collection_warnings.clone();
            let mut warnings_truncated = false;
            loop {
                let out_limits = OutputLimits {
                    truncated,
                    warnings_truncated,
                    continuation_token: continuation_token.clone(),
                    total_items: Some(items.len()),
                    returned_items: Some(count),
                    total_warnings: warnings_truncated.then_some(collection_warnings.len()),
                    returned_warnings: warnings_truncated.then_some(selected_warnings.len()),
                    ..OutputLimits::default()
                };
                let env = adaptive_agent_envelope(
                    &source,
                    val.clone(),
                    selected_warnings.clone(),
                    out_limits,
                    &collection_limits,
                )?;
                let encoded = serde_json::to_vec(&env)?;
                if encoded.len() < collection_cap {
                    expected_collection = Some(encoded);
                    break 'outer;
                }
                if selected_warnings.pop().is_some() {
                    warnings_truncated = true;
                    continue;
                }
                if count > 0 {
                    count -= 1;
                    continue 'outer;
                }
                break 'outer;
            }
        }
        assert_eq!(Some(actual_bytes), expected_collection);
        Ok(())
    }

    #[test]
    fn ndjson_done_reserve_handles_warning_digit_rollover_and_zero_items()
    -> Result<(), Box<dyn std::error::Error>> {
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let doc_ref = DocumentReference {
            id: "doc_123".into(),
            sha256: digest.into(),
        };
        let mut zero_buf = Vec::new();
        let mut zero_writer = NdjsonWriter::new(
            &mut zero_buf,
            QueryLimits::default(),
            "text".into(),
            digest.into(),
            0,
        )?;
        let zero_reserve = zero_writer.maximum_done_bytes()?;
        zero_writer.write_meta(&doc_ref)?;
        let zero_limits = zero_writer.finish()?;
        assert!(!zero_limits.truncated);
        let zero_done_line = std::str::from_utf8(&zero_buf)?
            .lines()
            .last()
            .ok_or("missing zero done line")?;
        assert!(zero_done_line.len() < zero_reserve);

        let mut warn_buf = Vec::new();
        let mut warn_writer = NdjsonWriter::new(
            &mut warn_buf,
            QueryLimits::default(),
            "text".into(),
            digest.into(),
            1,
        )?;
        warn_writer.write_meta(&doc_ref)?;
        for index in 0..10_u32 {
            let warn = diagnostic(
                "PDF_EXTGSTATE_IGNORED",
                &format!("warn {index}"),
                Some(index + 1),
                None,
            );
            assert!(warn_writer.write_warning(&warn)?);
            let reserve = warn_writer.maximum_done_bytes()?;
            let actual_done = OutputLimits {
                truncated: true,
                text_truncated: false,
                warnings_truncated: true,
                continuation_token: Some(ContinuationToken::encode("ndjson-text", 0, digest)),
                total_items: Some(1),
                returned_items: Some(1),
                total_warnings: Some(warn_writer.warnings_seen),
                returned_warnings: Some(warn_writer.warnings_emitted),
                projection: None,
                selected_fields: None,
            };
            let actual_done_bytes = serialized_json_len(&NdjsonDoneLine {
                seq: warn_writer.seq + 1,
                kind: "done",
                limits: &actual_done,
            })? + 1;
            assert!(actual_done_bytes <= reserve);
        }
        let tenth_before_emit_reserve = {
            let mut probe = NdjsonWriter::new(
                Vec::new(),
                QueryLimits::default(),
                "text".into(),
                digest.into(),
                1,
            )?;
            probe.warnings_seen = 10;
            probe.warnings_emitted = 9;
            probe.maximum_done_bytes()?
        };
        let worst_rollover_done = OutputLimits {
            truncated: true,
            text_truncated: false,
            warnings_truncated: true,
            continuation_token: Some(ContinuationToken::encode("ndjson-text", 0, digest)),
            total_items: Some(1),
            returned_items: Some(1),
            total_warnings: Some(10),
            returned_warnings: Some(10),
            projection: None,
            selected_fields: None,
        };
        let worst_rollover_len = serialized_json_len(&NdjsonDoneLine {
            seq: u64::MAX,
            kind: "done",
            limits: &worst_rollover_done,
        })? + 1;
        assert_eq!(tenth_before_emit_reserve, worst_rollover_len);
        warn_writer.finish()?;
        Ok(())
    }
}
