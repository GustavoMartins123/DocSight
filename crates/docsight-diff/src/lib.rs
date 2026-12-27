use docsight_core::{
    Block, BlockContent, Diagnostic, DocsightError, Document, DocumentFormat, DocumentSource,
    PngStreamWriter, Rect, ResourceBudget, TableBlock, write_directory_atomic_with,
    write_file_atomic,
};
use docsight_ingest::ingest_with_password_and_budget as load_doc_with_budget;
use docsight_ooxml::inspect_opc_parts_from_source;
use docsight_render::{
    DEFAULT_BAND_HEIGHT, PreparedDocument, RenderRequest, RenderTarget, prepare_page_render,
};
use docsight_tables::{TableDiffSummary, canonical_table_digest, diff_table_cells};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Removed,
    Modified,
    Moved,
}

impl std::fmt::Display for ChangeKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Added => write!(f, "added"),
            Self::Removed => write!(f, "removed"),
            Self::Modified => write!(f, "modified"),
            Self::Moved => write!(f, "moved"),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ChangeCounter {
    pub added: u32,
    pub removed: u32,
    pub modified: u32,
    pub moved: u32,
}

impl ChangeCounter {
    pub fn total(&self) -> u32 {
        self.added
            .saturating_add(self.removed)
            .saturating_add(self.modified)
            .saturating_add(self.moved)
    }

    pub fn format_images(&self) -> String {
        format!(
            "+{} / -{} / changed {} / moved {}",
            self.added, self.removed, self.modified, self.moved
        )
    }

    pub fn format_tables(&self) -> String {
        if self.added > 0 || self.removed > 0 {
            format!(
                "+{} / -{} / modified {} / moved {}",
                self.added, self.removed, self.modified, self.moved
            )
        } else {
            format!("{} modified / {} moved", self.modified, self.moved)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LineageRecord {
    pub id: String,
    pub status: LineageStatus,
    pub target_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_object: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_object: Option<String>,
    pub match_score: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<ChangeKind>,
    pub evidence: Vec<LineageEvidence>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<LineageCandidate>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineageStatus {
    Matched,
    Ambiguous,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineageEvidenceKind {
    NormalizedText,
    SourcePath,
    Style,
    Geometry,
    TableShape,
    ImageDigest,
    Neighborhood,
    ObjectConfidence,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LineageEvidence {
    pub kind: LineageEvidenceKind,
    pub score: f32,
    pub weight: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LineageCandidate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_object: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_object: Option<String>,
    pub match_score: f32,
    pub evidence: Vec<LineageEvidence>,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffSide {
    Before,
    After,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiffEvidence {
    pub side: DiffSide,
    pub code: String,
    pub message: String,
    pub effect: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticChangeRecord {
    pub kind: ChangeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    pub target_type: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lineage: Option<LineageRecord>,
    pub authoritative: bool,
    pub evidence: Vec<DiffEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table_diff: Option<TableDiffSummary>,
}

pub struct SemanticDiffOutcome {
    pub semantic: SemanticDiff,
    pub warnings: Vec<Diagnostic>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PackageDiff {
    pub added_parts: Vec<String>,
    pub removed_parts: Vec<String>,
    pub modified_parts: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SemanticDiff {
    pub total_changes: u32,
    pub headings: ChangeCounter,
    pub paragraphs: ChangeCounter,
    pub tables: ChangeCounter,
    pub images: ChangeCounter,
    pub records: Vec<SemanticChangeRecord>,
    pub lineage: Vec<LineageRecord>,
    pub lineage_ambiguous: u32,
    pub evidence_limited_changes: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageVisualDiff {
    pub page: u32,
    pub authoritative: bool,
    pub evidence_status: VisualDiffEvidenceStatus,
    pub reason_codes: Vec<String>,
    pub changed_pixels: u64,
    pub total_pixels: u64,
    pub change_fraction: f32,
    pub changed_regions: Vec<Rect>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<VisualDiffArtifact>,
    #[serde(skip_serializing)]
    pub diff_png: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VisualDiffArtifact {
    pub relative_path: String,
    pub media_type: String,
    pub bytes: u64,
    pub sha256: String,
    pub width_px: u32,
    pub height_px: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualDiffEvidenceStatus {
    #[default]
    Exact,
    EvidenceLimited,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VisualDiff {
    pub authoritative: bool,
    pub evidence_status: VisualDiffEvidenceStatus,
    pub reason_codes: Vec<String>,
    pub dpi: u16,
    pub threshold: u8,
    pub pages_before: u32,
    pub pages_after: u32,
    pub layout_changed_pages: u32,
    pub layout_regression_score: f32,
    pub largest_drift_pt: Option<f32>,
    pub largest_drift_page: Option<u32>,
    pub page_diffs: Vec<PageVisualDiff>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiffSummary {
    pub pages_before: u32,
    pub pages_after: u32,
    pub semantic_changes: u32,
    pub layout_changed_pages: u32,
    pub largest_drift_pt: Option<f32>,
    pub largest_drift_page: Option<u32>,
    pub images: ChangeCounter,
    pub tables: ChangeCounter,
    pub lineage_ambiguous: u32,
    pub evidence_limited_changes: u32,
    pub warnings: Vec<String>,
}

impl DiffSummary {
    pub fn format_summary(&self) -> String {
        let mut lines = Vec::new();
        lines.push(format!(
            "{:<18} {} → {}",
            "Pages", self.pages_before, self.pages_after
        ));
        lines.push(format!(
            "{:<18} {}",
            "Semantic changes", self.semantic_changes
        ));
        lines.push(format!(
            "{:<18} {} pages",
            "Layout changes", self.layout_changed_pages
        ));
        if let (Some(drift), Some(page)) = (self.largest_drift_pt, self.largest_drift_page) {
            lines.push(format!(
                "{:<18} page {}, {:.1} pt vertical",
                "Largest drift", page, drift
            ));
        }
        lines.push(format!("{:<18} {}", "Images", self.images.format_images()));
        lines.push(format!("{:<18} {}", "Tables", self.tables.format_tables()));
        if self.lineage_ambiguous > 0 {
            lines.push(format!(
                "{:<18} {}",
                "Lineage ambiguous", self.lineage_ambiguous
            ));
        }
        if self.evidence_limited_changes > 0 {
            lines.push(format!(
                "{:<18} {}",
                "Evidence-limited", self.evidence_limited_changes
            ));
        }
        for w in &self.warnings {
            lines.push(format!("{:<18} {}", "Warnings", w));
        }
        lines.join("\n")
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiffDocumentIdentity {
    pub id: String,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocumentDiffResult {
    pub format_before: DocumentFormat,
    pub format_after: DocumentFormat,
    pub before_document: DiffDocumentIdentity,
    pub after_document: DiffDocumentIdentity,
    pub package: PackageDiff,
    pub semantic: SemanticDiff,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visual: Option<VisualDiff>,
    pub summary: DiffSummary,
    pub warnings: Vec<Diagnostic>,
}

#[derive(Clone, Debug)]
pub struct DiffOptions {
    pub visual: bool,
    pub dpi: u16,
    pub threshold: u8,
    pub emit_visual_artifacts: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            visual: false,
            dpi: 144,
            threshold: 8,
            emit_visual_artifacts: false,
        }
    }
}

pub fn diff_documents(
    source_before: &DocumentSource,
    source_after: &DocumentSource,
    options: &DiffOptions,
) -> Result<DocumentDiffResult, DocsightError> {
    diff_documents_with_passwords(source_before, source_after, options, b"", b"")
}

pub fn diff_documents_with_passwords(
    source_before: &DocumentSource,
    source_after: &DocumentSource,
    options: &DiffOptions,
    password_before: &[u8],
    password_after: &[u8],
) -> Result<DocumentDiffResult, DocsightError> {
    diff_documents_with_passwords_and_budget(
        source_before,
        source_after,
        options,
        password_before,
        password_after,
        &ResourceBudget::default(),
    )
}

pub fn diff_documents_with_passwords_and_budget(
    source_before: &DocumentSource,
    source_after: &DocumentSource,
    options: &DiffOptions,
    password_before: &[u8],
    password_after: &[u8],
    budget: &ResourceBudget,
) -> Result<DocumentDiffResult, DocsightError> {
    diff_documents_with_passwords_budget_and_dir(
        source_before,
        source_after,
        options,
        password_before,
        password_after,
        budget,
        None,
    )
}

pub fn diff_documents_with_passwords_budget_and_dir(
    source_before: &DocumentSource,
    source_after: &DocumentSource,
    options: &DiffOptions,
    password_before: &[u8],
    password_after: &[u8],
    budget: &ResourceBudget,
    output_dir: Option<&std::path::Path>,
) -> Result<DocumentDiffResult, DocsightError> {
    budget.validate()?;
    let package = diff_package_with_budget(source_before, source_after, budget)?;
    let (
        semantic,
        pages_before,
        pages_after,
        visual,
        visual_warnings,
        largest_drift_pt,
        largest_drift_page,
        before_warnings,
        after_warnings,
        semantic_warnings,
    ) = if options.visual || options.emit_visual_artifacts {
        let prepared_before = PreparedDocument::open_with_password_and_budget(
            source_before,
            password_before,
            budget,
        )?;
        let prepared_after =
            PreparedDocument::open_with_password_and_budget(source_after, password_after, budget)?;
        let doc_before = prepared_before.document()?;
        let doc_after = prepared_after.document()?;
        let semantic_outcome = diff_semantic(doc_before, doc_after)?;
        let semantic = semantic_outcome.semantic;
        let semantic_warnings = semantic_outcome.warnings;
        let pages_before =
            u32::try_from(doc_before.pages.len()).map_err(|_| DocsightError::ResourceLimit {
                resource: "diff pages".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        let pages_after =
            u32::try_from(doc_after.pages.len()).map_err(|_| DocsightError::ResourceLimit {
                resource: "diff pages".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        let (visual, warnings, _) = if let Some(dir) = output_dir {
            write_directory_atomic_with(dir, |staging_dir| {
                let outcome = diff_visual_prepared(VisualDiffPreparedInputs {
                    prepared_before: &prepared_before,
                    prepared_after: &prepared_after,
                    doc_before,
                    doc_after,
                    dpi: options.dpi,
                    threshold: options.threshold,
                    emit_visual_artifacts: options.emit_visual_artifacts,
                    sink: VisualDiffSink::StagedDirectory(staging_dir),
                })?;
                let members = outcome
                    .0
                    .page_diffs
                    .iter()
                    .filter_map(|page| page.artifact.as_ref().map(|a| a.relative_path.clone()))
                    .collect();
                Ok((outcome, members))
            })?
        } else {
            diff_visual_prepared(VisualDiffPreparedInputs {
                prepared_before: &prepared_before,
                prepared_after: &prepared_after,
                doc_before,
                doc_after,
                dpi: options.dpi,
                threshold: options.threshold,
                emit_visual_artifacts: options.emit_visual_artifacts,
                sink: VisualDiffSink::Memory,
            })?
        };
        let drift_pt = visual.largest_drift_pt;
        let drift_page = visual.largest_drift_page;
        (
            semantic,
            pages_before,
            pages_after,
            Some(visual),
            warnings,
            drift_pt,
            drift_page,
            doc_before.warnings.clone(),
            doc_after.warnings.clone(),
            semantic_warnings,
        )
    } else {
        let doc_before = load_doc_with_budget(source_before, password_before, budget)?;
        let doc_after = load_doc_with_budget(source_after, password_after, budget)?;
        let semantic_outcome = diff_semantic(&doc_before, &doc_after)?;
        let semantic = semantic_outcome.semantic;
        let semantic_warnings = semantic_outcome.warnings;
        let pages_before =
            u32::try_from(doc_before.pages.len()).map_err(|_| DocsightError::ResourceLimit {
                resource: "diff pages".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        let pages_after =
            u32::try_from(doc_after.pages.len()).map_err(|_| DocsightError::ResourceLimit {
                resource: "diff pages".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        let (drift_pt, drift_page) = calculate_largest_drift(&doc_before, &doc_after);
        (
            semantic,
            pages_before,
            pages_after,
            None,
            Vec::new(),
            drift_pt,
            drift_page,
            doc_before.warnings,
            doc_after.warnings,
            semantic_warnings,
        )
    };

    let layout_changed_pages = visual
        .as_ref()
        .map(|v| v.layout_changed_pages)
        .unwrap_or_else(|| {
            if pages_before != pages_after {
                pages_before.abs_diff(pages_after)
            } else {
                0
            }
        });

    let mut combined_warnings = Vec::new();
    combined_warnings.extend(before_warnings);
    combined_warnings.extend(after_warnings);
    combined_warnings.extend(semantic_warnings);
    combined_warnings.extend(
        semantic
            .lineage
            .iter()
            .filter_map(lineage_ambiguity_warning),
    );
    combined_warnings.extend(visual_warnings);
    if let Some(visual) = &visual
        && !visual.authoritative
    {
        combined_warnings.push(visual_diff_evidence_warning(&visual.reason_codes));
    }

    let summary_warnings: Vec<String> = combined_warnings
        .iter()
        .map(|w| format!("{}: {}", w.code, w.message))
        .collect();

    let summary = DiffSummary {
        pages_before,
        pages_after,
        semantic_changes: semantic.total_changes,
        layout_changed_pages,
        largest_drift_pt,
        largest_drift_page,
        images: semantic.images.clone(),
        tables: semantic.tables.clone(),
        lineage_ambiguous: semantic.lineage_ambiguous,
        evidence_limited_changes: semantic.evidence_limited_changes,
        warnings: summary_warnings,
    };

    Ok(DocumentDiffResult {
        format_before: source_before.format(),
        format_after: source_after.format(),
        before_document: DiffDocumentIdentity {
            id: source_before.id(),
            sha256: source_before.sha256().to_owned(),
        },
        after_document: DiffDocumentIdentity {
            id: source_after.id(),
            sha256: source_after.sha256().to_owned(),
        },
        package,
        semantic,
        visual,
        summary,
        warnings: combined_warnings,
    })
}

fn visual_diff_evidence_warning(reason_codes: &[String]) -> Diagnostic {
    Diagnostic {
        code: "DIFF_VISUAL_EVIDENCE_LIMITED".to_owned(),
        severity: docsight_core::DiagnosticSeverity::Warning,
        message: format!(
            "visual diff uses deterministic approximated rendering affected by {}",
            reason_codes.join(", ")
        ),
        effect: "changed pixels and regions are valid for the DOCSIGHT render profile but are not source-faithful visual evidence"
            .to_owned(),
        object: None,
        page: None,
        occurrences: None,
    }
}

fn lineage_ambiguity_warning(record: &LineageRecord) -> Option<Diagnostic> {
    if record.status != LineageStatus::Ambiguous {
        return None;
    }
    let object = record
        .before_object
        .as_ref()
        .or(record.after_object.as_ref())
        .and_then(|id| docsight_core::ObjectId::from_raw(id).ok());
    Some(Diagnostic {
        code: "DIFF_LINEAGE_AMBIGUOUS".to_owned(),
        severity: docsight_core::DiagnosticSeverity::Warning,
        message: format!(
            "{} lineage has {} competing correspondence candidates",
            record.target_type,
            record.candidates.len()
        ),
        effect: "the related semantic additions or removals are not authoritative until the correspondence is resolved"
            .to_owned(),
        object,
        page: None,
        occurrences: None,
    })
}

pub fn diff_package(
    source_before: &DocumentSource,
    source_after: &DocumentSource,
) -> Result<PackageDiff, DocsightError> {
    diff_package_with_budget(source_before, source_after, &ResourceBudget::default())
}

pub fn diff_package_with_budget(
    source_before: &DocumentSource,
    source_after: &DocumentSource,
    budget: &ResourceBudget,
) -> Result<PackageDiff, DocsightError> {
    budget.validate()?;
    if source_before.format() == DocumentFormat::Docx
        && source_after.format() == DocumentFormat::Docx
    {
        let parts_before =
            inspect_opc_parts_from_source(std::sync::Arc::clone(source_before.source()), budget)?;
        let parts_after =
            inspect_opc_parts_from_source(std::sync::Arc::clone(source_after.source()), budget)?;

        let mut added_parts = Vec::new();
        let mut removed_parts = Vec::new();
        let mut modified_parts = Vec::new();

        for (name, digest_after) in &parts_after {
            if let Some(digest_before) = parts_before.get(name) {
                if digest_after != digest_before {
                    modified_parts.push(name.clone());
                }
            } else {
                added_parts.push(name.clone());
            }
        }

        for name in parts_before.keys() {
            if !parts_after.contains_key(name) {
                removed_parts.push(name.clone());
            }
        }

        added_parts.sort();
        removed_parts.sort();
        modified_parts.sort();

        Ok(PackageDiff {
            added_parts,
            removed_parts,
            modified_parts,
        })
    } else {
        let mut modified_parts = Vec::new();
        if source_before.sha256() != source_after.sha256() {
            modified_parts.push("document/content".to_owned());
        }
        Ok(PackageDiff {
            added_parts: Vec::new(),
            removed_parts: Vec::new(),
            modified_parts,
        })
    }
}

const TEXT_SIMILARITY_THRESHOLD: f32 = 0.6;
const STRUCTURAL_SIMILARITY_THRESHOLD: f32 = 0.5;
const AMBIGUITY_MARGIN: f32 = 0.05;

#[derive(Clone, Copy, Debug)]
struct CandidatePruningLimits {
    max_inverted_posting_len: usize,
    max_dense_neighbor_window: usize,
    max_candidates_per_item: usize,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum TargetKind {
    Heading,
    Paragraph,
    Table,
    Figure,
}

#[derive(Clone, Default)]
struct CachedText {
    digest: [u8; 32],
    tokens: Vec<u128>,
}

#[derive(Clone, Default)]
struct Neighborhood {
    previous: Option<Arc<CachedText>>,
    next: Option<Arc<CachedText>>,
}

#[derive(Clone)]
struct AlignItem {
    target_kind: TargetKind,
    document_sha256: Arc<str>,
    object_id: String,
    page: Option<u32>,
    bbox: Option<Rect>,
    source_path: String,
    style_id: Option<String>,
    table_shape: Option<(u32, u32)>,
    table_index: Option<usize>,
    image_digest: Option<String>,
    confidence: f32,
    neighborhood: Neighborhood,
    content_digest: [u8; 32],
    key_digest: [u8; 32],
    key_tokens: Vec<u128>,
    normalized_key: String,
    display: String,
}

#[derive(Clone, Copy)]
struct MatchedPair {
    before_index: usize,
    after_index: usize,
    exact: bool,
    signals: PairSignals,
}

#[derive(Clone, Copy)]
struct CandidatePair {
    before_index: usize,
    after_index: usize,
    exact: bool,
    signals: PairSignals,
}

struct Alignment {
    pairs: Vec<MatchedPair>,
    ambiguities: Vec<AlignmentAmbiguity>,
    warnings: Vec<Diagnostic>,
}

enum AlignmentAmbiguity {
    Candidates {
        anchor: AmbiguityAnchor,
        candidates: Vec<CandidatePair>,
    },
    ExactGroup {
        before_indices: Vec<usize>,
        after_indices: Vec<usize>,
    },
}

enum AmbiguityAnchor {
    Before(usize),
    After(usize),
}

struct DiffContext<'a> {
    target_type: &'a str,
    before_warnings: &'a [Diagnostic],
    after_warnings: &'a [Diagnostic],
    before_tables: &'a [&'a TableBlock],
    after_tables: &'a [&'a TableBlock],
}

struct AlignMetadata {
    style_id: Option<String>,
    table_shape: Option<(u32, u32)>,
    table_index: Option<usize>,
    image_digest: Option<String>,
}

#[derive(Clone, Copy)]
struct PairSignals {
    exact: bool,
    normalized_text: Option<f32>,
    source_path: Option<f32>,
    style: Option<f32>,
    geometry: Option<f32>,
    table_shape: Option<f32>,
    image_digest: Option<f32>,
    neighborhood: Option<f32>,
    object_confidence: f32,
    score: f32,
}

#[derive(Default)]
struct PruneTracker<'a> {
    token_buckets: BTreeSet<u128>,
    shingle_buckets: BTreeSet<[u8; 16]>,
    structural_buckets: BTreeSet<(u8, u64)>,
    source_path_buckets: BTreeSet<&'a str>,
    image_digest_buckets: BTreeSet<&'a str>,
    capped_items: u64,
    pruned_pairs: u64,
}

impl PruneTracker<'_> {
    fn bucket_count(&self) -> u64 {
        (self.token_buckets.len() as u64)
            .saturating_add(self.shingle_buckets.len() as u64)
            .saturating_add(self.structural_buckets.len() as u64)
            .saturating_add(self.source_path_buckets.len() as u64)
            .saturating_add(self.image_digest_buckets.len() as u64)
            .saturating_add(self.capped_items)
    }

    fn into_diagnostic(self, target_type: &str) -> Option<Diagnostic> {
        if self.pruned_pairs == 0 {
            return None;
        }
        let buckets = self.bucket_count().max(1);
        Some(Diagnostic {
            code: "DIFF_CANDIDATE_PRUNED".to_owned(),
            severity: docsight_core::DiagnosticSeverity::Warning,
            message: format!(
                "{target_type} candidate generation pruned {} candidate checks across {buckets} dense bucket(s)",
                self.pruned_pairs
            ),
            effect: "some low-rarity fuzzy correspondences may not be evaluated; exact and highest-overlap candidates remain covered"
                .to_owned(),
            object: None,
            page: None,
            occurrences: u32::try_from(buckets).ok(),
        })
    }
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn sha256_tagged(tag: &[u8], bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(tag);
    hasher.update([0]);
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
    hasher.finalize().into()
}

fn format_digest_label(digest: &[u8; 32]) -> String {
    let mut output = String::with_capacity(7 + 32);
    output.push_str("sha256:");
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn normalize_text(text: &str) -> String {
    text.split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn token_hash128(token: &str) -> u128 {
    let digest = Sha256::digest(token.as_bytes());
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    u128::from_be_bytes(bytes)
}

fn sorted_token_hashes(normalized: &str) -> Vec<u128> {
    let mut tokens: Vec<u128> = normalized
        .split(' ')
        .filter(|token| !token.is_empty())
        .map(token_hash128)
        .collect();
    tokens.sort_unstable();
    tokens.dedup();
    tokens
}

fn compute_shingles(normalized_text: &str) -> Vec<[u8; 16]> {
    let words: Vec<&str> = normalized_text
        .split(' ')
        .filter(|token| !token.is_empty())
        .collect();
    let mut shingles = Vec::with_capacity(words.len().saturating_sub(1));
    for pair in words.windows(2) {
        let mut hasher = Sha256::new();
        hasher.update(pair[0].as_bytes());
        hasher.update([0]);
        hasher.update(pair[1].as_bytes());
        let digest = hasher.finalize();
        let mut shingle = [0_u8; 16];
        shingle.copy_from_slice(&digest[..16]);
        shingles.push(shingle);
    }
    shingles.sort_unstable();
    shingles.dedup();
    shingles
}

fn cached_text(text: &str) -> CachedText {
    let normalized = normalize_text(text);
    let digest = sha256_bytes(normalized.as_bytes());
    let tokens = sorted_token_hashes(&normalized);
    CachedText { digest, tokens }
}

fn token_similarity(before: &[u128], after: &[u128]) -> f32 {
    if before.is_empty() && after.is_empty() {
        return 1.0;
    }
    if before.is_empty() || after.is_empty() {
        return 0.0;
    }
    let mut i = 0_usize;
    let mut j = 0_usize;
    let mut intersection = 0_usize;
    while i < before.len() && j < after.len() {
        match before[i].cmp(&after[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                intersection += 1;
                i += 1;
                j += 1;
            }
        }
    }
    let union = before.len() + after.len() - intersection;
    intersection as f32 / union as f32
}

#[cfg(test)]
fn text_similarity(before: &str, after: &str) -> f32 {
    token_similarity(&cached_text(before).tokens, &cached_text(after).tokens)
}

fn partition_exact_matches(
    before: &[AlignItem],
    after: &[AlignItem],
) -> (
    Vec<CandidatePair>,
    Vec<AlignmentAmbiguity>,
    Vec<bool>,
    Vec<bool>,
) {
    let before_groups = content_groups(before);
    let after_groups = content_groups(after);
    let mut pairs = Vec::new();
    let mut exact_groups = Vec::new();
    let mut handled_before = vec![false; before.len()];
    let mut handled_after = vec![false; after.len()];

    for (key, before_indices) in before_groups {
        let Some(after_indices) = after_groups.get(&key) else {
            continue;
        };
        if before_indices.len() == after_indices.len() {
            let group: Option<Vec<CandidatePair>> = before_indices
                .iter()
                .zip(after_indices)
                .map(|(&before_index, &after_index)| {
                    candidate_pair(
                        before_index,
                        after_index,
                        &before[before_index],
                        &after[after_index],
                    )
                    .filter(|candidate| candidate.exact)
                })
                .collect();
            if let Some(group) = group {
                for &b in &before_indices {
                    handled_before[b] = true;
                }
                for &a in after_indices {
                    handled_after[a] = true;
                }
                pairs.extend(group);
            }
        } else if !before_indices.is_empty() && !after_indices.is_empty() {
            for &b in &before_indices {
                handled_before[b] = true;
            }
            for &a in after_indices {
                handled_after[a] = true;
            }
            exact_groups.push(AlignmentAmbiguity::ExactGroup {
                before_indices,
                after_indices: after_indices.clone(),
            });
        }
    }
    (pairs, exact_groups, handled_before, handled_after)
}

fn content_groups(items: &[AlignItem]) -> BTreeMap<(TargetKind, [u8; 32]), Vec<usize>> {
    let mut groups: BTreeMap<(TargetKind, [u8; 32]), Vec<usize>> = BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        groups
            .entry((item.target_kind, item.content_digest))
            .or_default()
            .push(index);
    }
    groups
}

fn prefix_filter_len(token_count: usize) -> usize {
    if token_count == 0 {
        return 0;
    }
    let min_overlap = token_count.saturating_mul(19).saturating_add(99) / 100;
    token_count
        .saturating_sub(min_overlap)
        .saturating_add(1)
        .min(token_count)
}

fn collect_window(
    postings: &[usize],
    anchor: usize,
    radius: usize,
    out: &mut BTreeMap<usize, CandidateHit>,
) {
    let center = postings.partition_point(|&value| value < anchor);
    let start = center.saturating_sub(radius);
    let end = center.saturating_add(radius).min(postings.len());
    for &after_index in &postings[start..end] {
        out.entry(after_index)
            .and_modify(|hit| hit.hits = hit.hits.saturating_add(1))
            .or_insert(CandidateHit {
                exact_digest: false,
                hits: 1,
            });
    }
}

fn collect_structural_postings(
    postings: &[usize],
    anchor: usize,
    max_posting_len: Option<usize>,
    out: &mut BTreeMap<usize, CandidateHit>,
) -> usize {
    let Some(limit) = max_posting_len else {
        for &after_index in postings {
            out.entry(after_index)
                .and_modify(|hit| hit.hits = hit.hits.saturating_add(1))
                .or_insert(CandidateHit {
                    exact_digest: false,
                    hits: 1,
                });
        }
        return 0;
    };
    if postings.len() <= limit {
        for &after_index in postings {
            out.entry(after_index)
                .and_modify(|hit| hit.hits = hit.hits.saturating_add(1))
                .or_insert(CandidateHit {
                    exact_digest: false,
                    hits: 1,
                });
        }
        0
    } else {
        let half = limit / 2;
        let center = postings.partition_point(|&value| value < anchor);
        let max_start = postings.len() - limit;
        let start = center.saturating_sub(half).min(max_start);
        for &after_index in &postings[start..start + limit] {
            out.entry(after_index)
                .and_modify(|hit| hit.hits = hit.hits.saturating_add(1))
                .or_insert(CandidateHit {
                    exact_digest: false,
                    hits: 1,
                });
        }
        postings.len() - limit
    }
}

#[derive(Clone, Copy)]
struct CandidateHit {
    exact_digest: bool,
    hits: usize,
}

fn generate_candidates<'a>(
    before: &'a [AlignItem],
    after: &'a [AlignItem],
    handled_before: &[bool],
    handled_after: &[bool],
    target_type: &str,
    pruning: Option<CandidatePruningLimits>,
) -> (Vec<CandidatePair>, Vec<Diagnostic>) {
    let mut after_tokens: BTreeMap<u128, Vec<usize>> = BTreeMap::new();
    let mut after_table_shape: BTreeMap<(u32, u32), Vec<usize>> = BTreeMap::new();
    let mut after_table_rows: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    let mut after_table_cols: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    let mut after_source_path: BTreeMap<&'a str, Vec<usize>> = BTreeMap::new();
    let mut after_image_digest: BTreeMap<&'a str, Vec<usize>> = BTreeMap::new();

    for (after_index, item) in after.iter().enumerate() {
        if handled_after[after_index] {
            continue;
        }
        for &token in &item.key_tokens {
            after_tokens.entry(token).or_default().push(after_index);
        }
        if let Some((rows, cols)) = item.table_shape {
            after_table_shape
                .entry((rows, cols))
                .or_default()
                .push(after_index);
            after_table_rows.entry(rows).or_default().push(after_index);
            after_table_cols.entry(cols).or_default().push(after_index);
        }
        if !item.source_path.is_empty()
            && matches!(item.target_kind, TargetKind::Table | TargetKind::Figure)
        {
            after_source_path
                .entry(item.source_path.as_str())
                .or_default()
                .push(after_index);
        }
        if let Some(digest) = item.image_digest.as_deref() {
            after_image_digest
                .entry(digest)
                .or_default()
                .push(after_index);
        }
    }

    let mut after_shingles: Option<BTreeMap<[u8; 16], Vec<usize>>> = None;
    let mut prune = PruneTracker::default();
    let mut candidates = Vec::new();
    let mut per_item: BTreeMap<usize, CandidateHit> = BTreeMap::new();
    let mut ordered_tokens: Vec<(usize, u128)> = Vec::new();

    for (before_index, before_item) in before.iter().enumerate() {
        if handled_before[before_index] {
            continue;
        }
        per_item.clear();

        let max_posting = pruning.map(|limits| limits.max_inverted_posting_len);
        if let Some((rows, cols)) = before_item.table_shape {
            if let Some(postings) = after_table_shape.get(&(rows, cols)) {
                let skipped =
                    collect_structural_postings(postings, before_index, max_posting, &mut per_item);
                if skipped > 0 {
                    let key = (u64::from(rows) << 32) | u64::from(cols);
                    prune.structural_buckets.insert((0, key));
                    prune.pruned_pairs = prune.pruned_pairs.saturating_add(skipped as u64);
                }
            }
            if let Some(postings) = after_table_rows.get(&rows) {
                let skipped =
                    collect_structural_postings(postings, before_index, max_posting, &mut per_item);
                if skipped > 0 {
                    prune.structural_buckets.insert((1, u64::from(rows)));
                    prune.pruned_pairs = prune.pruned_pairs.saturating_add(skipped as u64);
                }
            }
            if let Some(postings) = after_table_cols.get(&cols) {
                let skipped =
                    collect_structural_postings(postings, before_index, max_posting, &mut per_item);
                if skipped > 0 {
                    prune.structural_buckets.insert((2, u64::from(cols)));
                    prune.pruned_pairs = prune.pruned_pairs.saturating_add(skipped as u64);
                }
            }
        }

        if let Some(digest) = before_item.image_digest.as_deref()
            && let Some(postings) = after_image_digest.get(digest)
        {
            let skipped =
                collect_structural_postings(postings, before_index, max_posting, &mut per_item);
            if skipped > 0 {
                prune.image_digest_buckets.insert(digest);
                prune.pruned_pairs = prune.pruned_pairs.saturating_add(skipped as u64);
            }
        }

        if !before_item.source_path.is_empty()
            && matches!(
                before_item.target_kind,
                TargetKind::Table | TargetKind::Figure
            )
            && let Some(postings) = after_source_path.get(before_item.source_path.as_str())
        {
            let skipped =
                collect_structural_postings(postings, before_index, max_posting, &mut per_item);
            if skipped > 0 {
                prune
                    .source_path_buckets
                    .insert(before_item.source_path.as_str());
                prune.pruned_pairs = prune.pruned_pairs.saturating_add(skipped as u64);
            }
        }

        ordered_tokens.clear();
        for &token in &before_item.key_tokens {
            let frequency = after_tokens.get(&token).map_or(0, Vec::len);
            ordered_tokens.push((frequency, token));
        }
        let is_text_only = before_item.table_shape.is_none() && before_item.image_digest.is_none();
        let token_limit = if is_text_only {
            ordered_tokens.sort_unstable();
            prefix_filter_len(ordered_tokens.len())
        } else {
            ordered_tokens.len()
        };

        let mut hit_dense_token = false;
        for &(frequency, token) in ordered_tokens.iter().take(token_limit) {
            if frequency == 0 {
                continue;
            }
            let Some(postings) = after_tokens.get(&token) else {
                continue;
            };
            if let Some(limits) = pruning
                && postings.len() > limits.max_inverted_posting_len
            {
                hit_dense_token = true;
                prune.token_buckets.insert(token);
                let window_max = limits.max_dense_neighbor_window.saturating_mul(2);
                let skipped = postings.len().saturating_sub(window_max);
                prune.pruned_pairs = prune.pruned_pairs.saturating_add(skipped as u64);
                collect_window(
                    postings,
                    before_index,
                    limits.max_dense_neighbor_window,
                    &mut per_item,
                );
            } else {
                for &after_index in postings {
                    per_item
                        .entry(after_index)
                        .and_modify(|hit| hit.hits = hit.hits.saturating_add(1))
                        .or_insert(CandidateHit {
                            exact_digest: false,
                            hits: 1,
                        });
                }
            }
        }

        if hit_dense_token && let Some(limits) = pruning {
            let shingle_index = after_shingles.get_or_insert_with(|| {
                let mut map: BTreeMap<[u8; 16], Vec<usize>> = BTreeMap::new();
                for (after_index, item) in after.iter().enumerate() {
                    if handled_after[after_index] {
                        continue;
                    }
                    for shingle in compute_shingles(&item.normalized_key) {
                        map.entry(shingle).or_default().push(after_index);
                    }
                }
                map
            });
            for shingle in compute_shingles(&before_item.normalized_key) {
                let Some(postings) = shingle_index.get(&shingle) else {
                    continue;
                };
                if postings.len() <= limits.max_inverted_posting_len {
                    for &after_index in postings {
                        per_item
                            .entry(after_index)
                            .and_modify(|hit| hit.hits = hit.hits.saturating_add(2))
                            .or_insert(CandidateHit {
                                exact_digest: false,
                                hits: 2,
                            });
                    }
                } else {
                    prune.shingle_buckets.insert(shingle);
                    let window_max = limits.max_dense_neighbor_window.saturating_mul(2);
                    let skipped = postings.len().saturating_sub(window_max);
                    prune.pruned_pairs = prune.pruned_pairs.saturating_add(skipped as u64);
                    collect_window(
                        postings,
                        before_index,
                        limits.max_dense_neighbor_window,
                        &mut per_item,
                    );
                }
            }
        }

        let selected_indices: Vec<usize> = if let Some(limits) = pruning
            && per_item.len() > limits.max_candidates_per_item
        {
            let mut ranked: Vec<(bool, Reverse<usize>, &str, usize)> = per_item
                .iter()
                .map(|(&after_index, &hit)| {
                    (
                        !hit.exact_digest,
                        Reverse(hit.hits),
                        after[after_index].object_id.as_str(),
                        after_index,
                    )
                })
                .collect();
            ranked.sort_unstable();
            let dropped = ranked.len() - limits.max_candidates_per_item;
            prune.capped_items = prune.capped_items.saturating_add(1);
            prune.pruned_pairs = prune.pruned_pairs.saturating_add(dropped as u64);
            ranked
                .into_iter()
                .take(limits.max_candidates_per_item)
                .map(|(_, _, _, after_index)| after_index)
                .collect()
        } else {
            per_item.keys().copied().collect()
        };

        for after_index in selected_indices {
            if let Some(candidate) =
                candidate_pair(before_index, after_index, before_item, &after[after_index])
            {
                candidates.push(candidate);
            }
        }
    }

    let warnings = prune.into_diagnostic(target_type).into_iter().collect();
    (candidates, warnings)
}

#[allow(dead_code)]
fn align_items(before: &[AlignItem], after: &[AlignItem], target_type: &str) -> Alignment {
    align_items_with_pruning(before, after, target_type, None)
}

fn align_items_with_pruning(
    before: &[AlignItem],
    after: &[AlignItem],
    target_type: &str,
    pruning: Option<CandidatePruningLimits>,
) -> Alignment {
    let (ordered, exact_groups, handled_before, handled_after) =
        partition_exact_matches(before, after);

    let (mut candidates, warnings) = generate_candidates(
        before,
        after,
        &handled_before,
        &handled_after,
        target_type,
        pruning,
    );
    candidates.sort_by(|left, right| {
        right
            .signals
            .score
            .total_cmp(&left.signals.score)
            .then_with(|| {
                before[left.before_index]
                    .object_id
                    .cmp(&before[right.before_index].object_id)
            })
            .then_with(|| {
                after[left.after_index]
                    .object_id
                    .cmp(&after[right.after_index].object_id)
            })
    });

    let mut before_adj: Vec<Vec<usize>> = vec![Vec::new(); before.len()];
    let mut after_adj: Vec<Vec<usize>> = vec![Vec::new(); after.len()];
    for (pair_index, candidate) in candidates.iter().enumerate() {
        before_adj[candidate.before_index].push(pair_index);
        after_adj[candidate.after_index].push(pair_index);
    }

    let mut before_ambiguous = BTreeMap::new();
    let mut ambiguous_before = vec![false; before.len()];
    for (before_index, adj) in before_adj.iter().enumerate() {
        if let Some(contenders) = competing_candidates_from_adj(&candidates, adj) {
            ambiguous_before[before_index] = true;
            before_ambiguous.insert(before_index, contenders);
        }
    }

    let mut after_ambiguous = BTreeMap::new();
    let mut ambiguous_after = vec![false; after.len()];
    for (after_index, adj) in after_adj.iter().enumerate() {
        if let Some(contenders) = competing_candidates_from_adj(&candidates, adj) {
            ambiguous_after[after_index] = true;
            after_ambiguous.insert(after_index, contenders);
        }
    }

    let mut before_matched = vec![false; before.len()];
    let mut after_matched = vec![false; after.len()];
    let mut pairs: Vec<MatchedPair> = ordered
        .into_iter()
        .map(|candidate| MatchedPair {
            before_index: candidate.before_index,
            after_index: candidate.after_index,
            exact: candidate.exact,
            signals: candidate.signals,
        })
        .collect();
    for candidate in &candidates {
        if ambiguous_before[candidate.before_index]
            || ambiguous_after[candidate.after_index]
            || before_matched[candidate.before_index]
            || after_matched[candidate.after_index]
        {
            continue;
        }
        before_matched[candidate.before_index] = true;
        after_matched[candidate.after_index] = true;
        pairs.push(MatchedPair {
            before_index: candidate.before_index,
            after_index: candidate.after_index,
            exact: candidate.exact,
            signals: candidate.signals,
        });
    }
    pairs.sort_by(|left, right| {
        left.after_index
            .cmp(&right.after_index)
            .then_with(|| left.before_index.cmp(&right.before_index))
    });

    let mut ambiguities = exact_groups;
    let mut covered_after = vec![false; after.len()];
    for (before_index, contenders) in before_ambiguous {
        for contender in &contenders {
            covered_after[contender.after_index] = true;
        }
        ambiguities.push(AlignmentAmbiguity::Candidates {
            anchor: AmbiguityAnchor::Before(before_index),
            candidates: contenders,
        });
    }
    for (after_index, contenders) in after_ambiguous {
        if covered_after[after_index] {
            continue;
        }
        ambiguities.push(AlignmentAmbiguity::Candidates {
            anchor: AmbiguityAnchor::After(after_index),
            candidates: contenders,
        });
    }
    ambiguities.sort_by(|left, right| {
        ambiguity_anchor_key(left, before, after).cmp(&ambiguity_anchor_key(right, before, after))
    });

    Alignment {
        pairs,
        ambiguities,
        warnings,
    }
}

fn competing_candidates_from_adj(
    candidates: &[CandidatePair],
    adj: &[usize],
) -> Option<Vec<CandidatePair>> {
    let &first_index = adj.first()?;
    let &second_index = adj.get(1)?;
    let best_score = candidates[first_index].signals.score;
    if best_score - candidates[second_index].signals.score > AMBIGUITY_MARGIN {
        return None;
    }
    let contenders: Vec<CandidatePair> = adj
        .iter()
        .map(|&pair_index| candidates[pair_index])
        .take_while(|candidate| best_score - candidate.signals.score <= AMBIGUITY_MARGIN)
        .collect();
    (contenders.len() > 1).then_some(contenders)
}

fn add_weight(total: &mut f32, weighted: &mut f32, score: f32, weight: f32) {
    *total += weight;
    *weighted += score * weight;
}

fn neighborhood_score(before: &Neighborhood, after: &Neighborhood) -> Option<f32> {
    let mut total = 0.0_f32;
    let mut count = 0.0_f32;
    if let (Some(before_previous), Some(after_previous)) = (&before.previous, &after.previous) {
        total += token_similarity(&before_previous.tokens, &after_previous.tokens);
        count += 1.0;
    }
    if let (Some(before_next), Some(after_next)) = (&before.next, &after.next) {
        total += token_similarity(&before_next.tokens, &after_next.tokens);
        count += 1.0;
    }
    (count > 0.0).then_some(total / count)
}

fn pair_signals(before: &AlignItem, after: &AlignItem) -> PairSignals {
    let exact =
        before.target_kind == after.target_kind && before.content_digest == after.content_digest;
    let mut total_weight = 0.0_f32;
    let mut weighted_score = 0.0_f32;
    let normalized_text =
        (!before.key_tokens.is_empty() || !after.key_tokens.is_empty()).then(|| {
            let score = if exact {
                1.0
            } else {
                token_similarity(&before.key_tokens, &after.key_tokens)
            };
            add_weight(&mut total_weight, &mut weighted_score, score, 0.45);
            score
        });
    let source_path =
        (!before.source_path.is_empty() || !after.source_path.is_empty()).then(|| {
            let score = if before.source_path == after.source_path {
                1.0
            } else {
                0.0
            };
            add_weight(&mut total_weight, &mut weighted_score, score, 0.15);
            score
        });
    let style =
        before
            .style_id
            .as_ref()
            .zip(after.style_id.as_ref())
            .map(|(before_style, after_style)| {
                let score = if before_style == after_style {
                    1.0
                } else {
                    0.0
                };
                add_weight(&mut total_weight, &mut weighted_score, score, 0.08);
                score
            });
    let geometry = before
        .bbox
        .zip(after.bbox)
        .map(|(before_bbox, after_bbox)| {
            let score = geometry_similarity(before.page, before_bbox, after.page, after_bbox);
            add_weight(&mut total_weight, &mut weighted_score, score, 0.08);
            score
        });
    let table_shape =
        before
            .table_shape
            .zip(after.table_shape)
            .map(|(before_shape, after_shape)| {
                let score = table_shape_similarity(before_shape, after_shape);
                add_weight(&mut total_weight, &mut weighted_score, score, 0.25);
                score
            });
    let image_digest = before
        .image_digest
        .as_ref()
        .zip(after.image_digest.as_ref())
        .map(|(before_digest, after_digest)| {
            let score = if before_digest == after_digest {
                1.0
            } else {
                0.0
            };
            add_weight(&mut total_weight, &mut weighted_score, score, 0.40);
            score
        });
    let neighborhood = neighborhood_score(&before.neighborhood, &after.neighborhood);
    if let Some(score) = neighborhood {
        add_weight(&mut total_weight, &mut weighted_score, score, 0.09);
    }
    let object_confidence = before.confidence.min(after.confidence).clamp(0.0, 1.0);
    add_weight(
        &mut total_weight,
        &mut weighted_score,
        object_confidence,
        0.05,
    );
    PairSignals {
        exact,
        normalized_text,
        source_path,
        style,
        geometry,
        table_shape,
        image_digest,
        neighborhood,
        object_confidence,
        score: if total_weight <= 0.0 {
            0.0
        } else {
            weighted_score / total_weight
        },
    }
}

fn candidate_pair(
    before_index: usize,
    after_index: usize,
    before: &AlignItem,
    after: &AlignItem,
) -> Option<CandidatePair> {
    let signals = pair_signals(before, after);
    let threshold =
        if signals.exact || before.table_shape.is_some() || before.image_digest.is_some() {
            STRUCTURAL_SIMILARITY_THRESHOLD
        } else {
            TEXT_SIMILARITY_THRESHOLD
        };
    if signals.score < threshold {
        return None;
    }
    Some(CandidatePair {
        before_index,
        after_index,
        exact: signals.exact,
        signals,
    })
}

fn lineage_evidence(
    before: &AlignItem,
    after: &AlignItem,
    signals: PairSignals,
) -> Vec<LineageEvidence> {
    let mut evidence = Vec::new();
    if let Some(score) = signals.normalized_text {
        evidence.push(LineageEvidence {
            kind: LineageEvidenceKind::NormalizedText,
            score,
            weight: 0.45,
            before: Some(format_digest_label(&before.key_digest)),
            after: Some(format_digest_label(&after.key_digest)),
        });
    }
    if let Some(score) = signals.source_path {
        evidence.push(LineageEvidence {
            kind: LineageEvidenceKind::SourcePath,
            score,
            weight: 0.15,
            before: Some(before.source_path.clone()),
            after: Some(after.source_path.clone()),
        });
    }
    if let Some(score) = signals.style
        && let (Some(before_style), Some(after_style)) = (&before.style_id, &after.style_id)
    {
        evidence.push(LineageEvidence {
            kind: LineageEvidenceKind::Style,
            score,
            weight: 0.08,
            before: Some(before_style.clone()),
            after: Some(after_style.clone()),
        });
    }
    if let Some(score) = signals.geometry
        && let (Some(before_bbox), Some(after_bbox)) = (before.bbox, after.bbox)
    {
        evidence.push(LineageEvidence {
            kind: LineageEvidenceKind::Geometry,
            score,
            weight: 0.08,
            before: Some(geometry_label(before.page, before_bbox)),
            after: Some(geometry_label(after.page, after_bbox)),
        });
    }
    if let Some(score) = signals.table_shape
        && let (Some(before_shape), Some(after_shape)) = (before.table_shape, after.table_shape)
    {
        evidence.push(LineageEvidence {
            kind: LineageEvidenceKind::TableShape,
            score,
            weight: 0.25,
            before: Some(format!("{}x{}", before_shape.0, before_shape.1)),
            after: Some(format!("{}x{}", after_shape.0, after_shape.1)),
        });
    }
    if let Some(score) = signals.image_digest
        && let (Some(before_digest), Some(after_digest)) =
            (&before.image_digest, &after.image_digest)
    {
        evidence.push(LineageEvidence {
            kind: LineageEvidenceKind::ImageDigest,
            score,
            weight: 0.40,
            before: Some(before_digest.clone()),
            after: Some(after_digest.clone()),
        });
    }
    if let Some(score) = signals.neighborhood {
        evidence.push(LineageEvidence {
            kind: LineageEvidenceKind::Neighborhood,
            score,
            weight: 0.09,
            before: Some(neighborhood_label(&before.neighborhood)),
            after: Some(neighborhood_label(&after.neighborhood)),
        });
    }
    evidence.push(LineageEvidence {
        kind: LineageEvidenceKind::ObjectConfidence,
        score: signals.object_confidence,
        weight: 0.05,
        before: Some(format!("{:.3}", before.confidence)),
        after: Some(format!("{:.3}", after.confidence)),
    });
    evidence
}

fn geometry_similarity(
    before_page: Option<u32>,
    before: Rect,
    after_page: Option<u32>,
    after: Rect,
) -> f32 {
    if before_page != after_page {
        return 0.0;
    }
    let before_center_x = (before.x0 + before.x1) / 2.0;
    let before_center_y = (before.y0 + before.y1) / 2.0;
    let after_center_x = (after.x0 + after.x1) / 2.0;
    let after_center_y = (after.y0 + after.y1) / 2.0;
    let distance = (before_center_x - after_center_x).abs()
        + (before_center_y - after_center_y).abs()
        + (before.width() - after.width()).abs()
        + (before.height() - after.height()).abs();
    (1.0 - distance / 720.0).clamp(0.0, 1.0)
}

fn table_shape_similarity(before: (u32, u32), after: (u32, u32)) -> f32 {
    let rows = before.0.min(after.0) as f32 / before.0.max(after.0).max(1) as f32;
    let columns = before.1.min(after.1) as f32 / before.1.max(after.1).max(1) as f32;
    (rows + columns) / 2.0
}

fn geometry_label(page: Option<u32>, bbox: Rect) -> String {
    let page = page.map_or_else(|| "unknown".to_owned(), |value| value.to_string());
    format!(
        "p{page}:{:.2},{:.2},{:.2},{:.2}",
        bbox.x0, bbox.y0, bbox.x1, bbox.y1
    )
}

fn neighborhood_label(neighborhood: &Neighborhood) -> String {
    let previous = neighborhood.previous.as_ref().map_or_else(
        || "none".to_owned(),
        |value| format_digest_label(&value.digest),
    );
    let next = neighborhood.next.as_ref().map_or_else(
        || "none".to_owned(),
        |value| format_digest_label(&value.digest),
    );
    format!("previous={previous};next={next}")
}

fn moved_exact_pairs(pairs: &[MatchedPair]) -> BTreeSet<usize> {
    let exact_positions: Vec<usize> = pairs
        .iter()
        .enumerate()
        .filter(|(_, pair)| pair.exact)
        .map(|(position, _)| position)
        .collect();
    if exact_positions.is_empty() {
        return BTreeSet::new();
    }
    let mut tails: Vec<usize> = Vec::new();
    let mut previous: Vec<usize> = vec![usize::MAX; exact_positions.len()];
    for (slot, &pair_pos) in exact_positions.iter().enumerate() {
        let value = pairs[pair_pos].before_index;
        let pile = tails
            .partition_point(|&tail_slot| pairs[exact_positions[tail_slot]].before_index < value);
        if pile > 0 {
            previous[slot] = tails[pile - 1];
        }
        if pile == tails.len() {
            tails.push(slot);
        } else {
            tails[pile] = slot;
        }
    }
    let mut stable = BTreeSet::new();
    let mut current = tails.last().copied();
    while let Some(slot) = current {
        stable.insert(exact_positions[slot]);
        let next = previous[slot];
        current = if next == usize::MAX { None } else { Some(next) };
    }
    stable
}

fn lineage_id(target_type: &str, before: &AlignItem, after: &AlignItem) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(target_type.as_bytes());
    hasher.update([0]);
    hasher.update(before.document_sha256.as_bytes());
    hasher.update([0]);
    hasher.update(before.object_id.as_bytes());
    hasher.update([0]);
    hasher.update(after.document_sha256.as_bytes());
    hasher.update([0]);
    hasher.update(after.object_id.as_bytes());
    let digest = hasher.finalize();
    let suffix: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("lin_{suffix}")
}

fn ambiguity_id(
    target_type: &str,
    anchor: &AmbiguityAnchor,
    candidates: &[CandidatePair],
    before: &[AlignItem],
    after: &[AlignItem],
) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(target_type.as_bytes());
    hasher.update([0]);
    match anchor {
        AmbiguityAnchor::Before(index) => {
            hasher.update(b"before");
            hasher.update([0]);
            hasher.update(before[*index].document_sha256.as_bytes());
            hasher.update([0]);
            hasher.update(before[*index].object_id.as_bytes());
        }
        AmbiguityAnchor::After(index) => {
            hasher.update(b"after");
            hasher.update([0]);
            hasher.update(after[*index].document_sha256.as_bytes());
            hasher.update([0]);
            hasher.update(after[*index].object_id.as_bytes());
        }
    }
    for candidate in candidates {
        hasher.update([0]);
        hasher.update(before[candidate.before_index].object_id.as_bytes());
        hasher.update([0]);
        hasher.update(after[candidate.after_index].object_id.as_bytes());
    }
    let digest = hasher.finalize();
    let suffix: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("lin_{suffix}")
}

fn ambiguity_anchor_key(
    ambiguity: &AlignmentAmbiguity,
    before: &[AlignItem],
    after: &[AlignItem],
) -> (u8, String) {
    match ambiguity {
        AlignmentAmbiguity::Candidates { anchor, .. } => match anchor {
            AmbiguityAnchor::Before(index) => (0, before[*index].object_id.clone()),
            AmbiguityAnchor::After(index) => (1, after[*index].object_id.clone()),
        },
        AlignmentAmbiguity::ExactGroup { before_indices, .. } => {
            (2, before[before_indices[0]].object_id.clone())
        }
    }
}

fn matched_lineage(
    target_type: &str,
    before: &AlignItem,
    after: &AlignItem,
    pair: &MatchedPair,
    kind: Option<ChangeKind>,
) -> LineageRecord {
    LineageRecord {
        id: lineage_id(target_type, before, after),
        status: LineageStatus::Matched,
        target_type: target_type.to_owned(),
        before_object: Some(before.object_id.clone()),
        after_object: Some(after.object_id.clone()),
        match_score: pair.signals.score,
        kind,
        evidence: lineage_evidence(before, after, pair.signals),
        candidates: Vec::new(),
    }
}

fn ambiguous_lineage(
    target_type: &str,
    ambiguity: &AlignmentAmbiguity,
    before: &[AlignItem],
    after: &[AlignItem],
) -> LineageRecord {
    match ambiguity {
        AlignmentAmbiguity::Candidates {
            anchor,
            candidates: raw_candidates,
        } => {
            let (before_object, after_object) = match anchor {
                AmbiguityAnchor::Before(index) => (Some(before[*index].object_id.clone()), None),
                AmbiguityAnchor::After(index) => (None, Some(after[*index].object_id.clone())),
            };
            let match_score = raw_candidates
                .first()
                .map_or(0.0, |candidate| candidate.signals.score);
            let candidates = raw_candidates
                .iter()
                .map(|candidate| LineageCandidate {
                    before_object: Some(before[candidate.before_index].object_id.clone()),
                    after_object: Some(after[candidate.after_index].object_id.clone()),
                    match_score: candidate.signals.score,
                    evidence: lineage_evidence(
                        &before[candidate.before_index],
                        &after[candidate.after_index],
                        candidate.signals,
                    ),
                })
                .collect();
            let evidence = raw_candidates.first().map_or_else(Vec::new, |candidate| {
                lineage_evidence(
                    &before[candidate.before_index],
                    &after[candidate.after_index],
                    candidate.signals,
                )
            });
            LineageRecord {
                id: ambiguity_id(target_type, anchor, raw_candidates, before, after),
                status: LineageStatus::Ambiguous,
                target_type: target_type.to_owned(),
                before_object,
                after_object,
                match_score,
                kind: None,
                evidence,
                candidates,
            }
        }
        AlignmentAmbiguity::ExactGroup {
            before_indices,
            after_indices,
        } => {
            let anchor_before = &before[before_indices[0]];
            let sample_after = &after[after_indices[0]];
            let sample_signals = pair_signals(anchor_before, sample_after);
            let sample_evidence = lineage_evidence(anchor_before, sample_after, sample_signals);
            let mut hasher = Sha256::new();
            hasher.update(target_type.as_bytes());
            hasher.update([0]);
            hasher.update(b"exact_group");
            hasher.update([0]);
            hasher.update(anchor_before.document_sha256.as_bytes());
            hasher.update([0]);
            hasher.update(sample_after.document_sha256.as_bytes());
            hasher.update([0]);
            hasher.update(anchor_before.content_digest);
            for &bi in before_indices {
                hasher.update([0]);
                hasher.update(before[bi].object_id.as_bytes());
            }
            for &ai in after_indices {
                hasher.update([0]);
                hasher.update(after[ai].object_id.as_bytes());
            }
            let digest = hasher.finalize();
            let suffix: String = digest[..16]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let candidates = after_indices
                .iter()
                .map(|&ai| LineageCandidate {
                    before_object: Some(anchor_before.object_id.clone()),
                    after_object: Some(after[ai].object_id.clone()),
                    match_score: sample_signals.score,
                    evidence: Vec::new(),
                })
                .collect();
            LineageRecord {
                id: format!("lin_{suffix}"),
                status: LineageStatus::Ambiguous,
                target_type: target_type.to_owned(),
                before_object: Some(anchor_before.object_id.clone()),
                after_object: None,
                match_score: sample_signals.score,
                kind: None,
                evidence: sample_evidence,
                candidates,
            }
        }
    }
}

fn push_change_record(
    records: &mut Vec<SemanticChangeRecord>,
    counter: &mut ChangeCounter,
    context: &DiffContext<'_>,
    kind: ChangeKind,
    before_item: Option<&AlignItem>,
    after_item: Option<&AlignItem>,
    lineage: Option<LineageRecord>,
) -> Result<(), DocsightError> {
    let (object_id, page) = match (kind, before_item, after_item) {
        (ChangeKind::Removed, Some(before), _) => (Some(before.object_id.clone()), before.page),
        (_, _, Some(after)) => (Some(after.object_id.clone()), after.page),
        (_, Some(before), _) => (Some(before.object_id.clone()), before.page),
        (_, None, None) => (None, None),
    };
    let table_diff = match (kind, before_item, after_item) {
        (ChangeKind::Modified, Some(before), Some(after))
            if before.target_kind == TargetKind::Table
                && after.target_kind == TargetKind::Table =>
        {
            match (before.table_index, after.table_index) {
                (Some(before_idx), Some(after_idx)) => Some(diff_table_cells(
                    context.before_tables[before_idx],
                    context.after_tables[after_idx],
                )),
                _ => None,
            }
        }
        _ => None,
    };
    let (description, before_text, after_text) = match (before_item, after_item) {
        (Some(before), Some(after)) if kind == ChangeKind::Modified => {
            let score = lineage.as_ref().map_or(1.0, |record| record.match_score);
            let description = match table_diff.as_ref().map(TableDiffSummary::format_summary) {
                Some(detail) if !detail.is_empty() => format!(
                    "{target_type} modified (match score {score:.3}): {detail}",
                    target_type = context.target_type
                ),
                _ => format!(
                    "{target_type} modified (match score {score:.3})",
                    target_type = context.target_type
                ),
            };
            (
                description,
                Some(before.display.clone()),
                Some(after.display.clone()),
            )
        }
        (Some(before), Some(after)) => (
            format!(
                "{target_type} moved: was position-linked to \"{}\"",
                before.display,
                target_type = context.target_type
            ),
            Some(before.display.clone()),
            Some(after.display.clone()),
        ),
        (None, Some(after)) => (
            format!("{} added: \"{}\"", context.target_type, after.display),
            None,
            Some(after.display.clone()),
        ),
        (Some(before), None) => (
            format!("{} removed: \"{}\"", context.target_type, before.display),
            Some(before.display.clone()),
            None,
        ),
        (None, None) => (format!("{} changed", context.target_type), None, None),
    };
    increment_counter(counter, kind)?;
    let evidence = diff_evidence(before_item, after_item, context);
    let authoritative = evidence.is_empty()
        && lineage
            .as_ref()
            .is_none_or(|record| record.status == LineageStatus::Matched);
    records.push(SemanticChangeRecord {
        kind,
        object_id,
        page,
        target_type: context.target_type.to_owned(),
        description,
        before: before_text,
        after: after_text,
        lineage,
        authoritative,
        evidence,
        table_diff,
    });
    Ok(())
}

fn increment_counter(counter: &mut ChangeCounter, kind: ChangeKind) -> Result<(), DocsightError> {
    let value = match kind {
        ChangeKind::Added => &mut counter.added,
        ChangeKind::Removed => &mut counter.removed,
        ChangeKind::Modified => &mut counter.modified,
        ChangeKind::Moved => &mut counter.moved,
    };
    *value = value
        .checked_add(1)
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "semantic diff changes".to_owned(),
            limit: u64::from(u32::MAX),
        })?;
    Ok(())
}

fn diff_collection(
    before: &[AlignItem],
    after: &[AlignItem],
    context: &DiffContext<'_>,
    pruning: Option<CandidatePruningLimits>,
    records: &mut Vec<SemanticChangeRecord>,
    lineage: &mut Vec<LineageRecord>,
    warnings: &mut Vec<Diagnostic>,
) -> Result<ChangeCounter, DocsightError> {
    let mut counter = ChangeCounter::default();
    let alignment = align_items_with_pruning(before, after, context.target_type, pruning);
    warnings.extend(alignment.warnings);
    let stable_positions = moved_exact_pairs(&alignment.pairs);

    let mut handled_before = vec![false; before.len()];
    let mut handled_after = vec![false; after.len()];
    let mut ambiguous_before = BTreeMap::new();
    let mut ambiguous_after = BTreeMap::new();
    for ambiguity in &alignment.ambiguities {
        let record = ambiguous_lineage(context.target_type, ambiguity, before, after);
        match ambiguity {
            AlignmentAmbiguity::Candidates { anchor, candidates } => match anchor {
                AmbiguityAnchor::Before(index) => {
                    ambiguous_before.insert(*index, record.clone());
                    for candidate in candidates {
                        ambiguous_after
                            .entry(candidate.after_index)
                            .or_insert_with(|| record.clone());
                    }
                }
                AmbiguityAnchor::After(index) => {
                    ambiguous_after.insert(*index, record.clone());
                    for candidate in candidates {
                        ambiguous_before
                            .entry(candidate.before_index)
                            .or_insert_with(|| record.clone());
                    }
                }
            },
            AlignmentAmbiguity::ExactGroup {
                before_indices,
                after_indices,
            } => {
                for &bi in before_indices {
                    ambiguous_before.insert(bi, record.clone());
                }
                for &ai in after_indices {
                    ambiguous_after.entry(ai).or_insert_with(|| record.clone());
                }
            }
        }
        lineage.push(record);
    }

    for (position, pair) in alignment.pairs.iter().enumerate() {
        handled_before[pair.before_index] = true;
        handled_after[pair.after_index] = true;
        if pair.exact && stable_positions.contains(&position) {
            lineage.push(matched_lineage(
                context.target_type,
                &before[pair.before_index],
                &after[pair.after_index],
                pair,
                None,
            ));
            continue;
        }
        let kind = if pair.exact {
            ChangeKind::Moved
        } else {
            ChangeKind::Modified
        };
        let summary_lineage = matched_lineage(
            context.target_type,
            &before[pair.before_index],
            &after[pair.after_index],
            pair,
            None,
        );
        let record_lineage = LineageRecord {
            kind: Some(kind),
            ..summary_lineage.clone()
        };
        lineage.push(summary_lineage);
        push_change_record(
            records,
            &mut counter,
            context,
            kind,
            Some(&before[pair.before_index]),
            Some(&after[pair.after_index]),
            Some(record_lineage),
        )?;
    }

    for (index, item) in after.iter().enumerate() {
        if !handled_after[index] {
            push_change_record(
                records,
                &mut counter,
                context,
                ChangeKind::Added,
                None,
                Some(item),
                ambiguous_after.get(&index).cloned(),
            )?;
        }
    }
    for (index, item) in before.iter().enumerate() {
        if !handled_before[index] {
            push_change_record(
                records,
                &mut counter,
                context,
                ChangeKind::Removed,
                Some(item),
                None,
                ambiguous_before.get(&index).cloned(),
            )?;
        }
    }

    Ok(counter)
}

pub fn diff_semantic(
    before: &Document,
    after: &Document,
) -> Result<SemanticDiffOutcome, DocsightError> {
    diff_semantic_with_pruning(before, after, None)
}

fn diff_semantic_with_pruning(
    before: &Document,
    after: &Document,
    pruning: Option<CandidatePruningLimits>,
) -> Result<SemanticDiffOutcome, DocsightError> {
    let mut records = Vec::new();
    let mut lineage = Vec::new();
    let mut warnings = Vec::new();
    let before_sha: Arc<str> = Arc::from(before.sha256.as_str());
    let after_sha: Arc<str> = Arc::from(after.sha256.as_str());
    let before_neighborhoods = document_neighborhoods(before);
    let after_neighborhoods = document_neighborhoods(after);

    let heading_items = |document: &Document,
                         doc_sha: &Arc<str>,
                         neighborhoods: &BTreeMap<docsight_core::ObjectId, Neighborhood>|
     -> Vec<AlignItem> {
        document
            .headings()
            .map(|(block, heading)| {
                let key = normalize_text(&format!("h{}:{}", heading.level, heading.text));
                align_item(
                    TargetKind::Heading,
                    doc_sha,
                    neighborhoods,
                    block,
                    key,
                    None,
                    heading.text.clone(),
                    AlignMetadata {
                        style_id: heading.style_id.clone(),
                        table_shape: None,
                        table_index: None,
                        image_digest: None,
                    },
                )
            })
            .collect()
    };
    let headings = {
        let b = heading_items(before, &before_sha, &before_neighborhoods);
        let a = heading_items(after, &after_sha, &after_neighborhoods);
        diff_collection(
            &b,
            &a,
            &DiffContext {
                target_type: "heading",
                before_warnings: &before.warnings,
                after_warnings: &after.warnings,
                before_tables: &[],
                after_tables: &[],
            },
            pruning,
            &mut records,
            &mut lineage,
            &mut warnings,
        )?
    };

    let paragraph_items = |document: &Document,
                           doc_sha: &Arc<str>,
                           neighborhoods: &BTreeMap<docsight_core::ObjectId, Neighborhood>|
     -> Vec<AlignItem> {
        document
            .paragraphs()
            .map(|(block, paragraph)| {
                let key = normalize_text(&paragraph.text);
                align_item(
                    TargetKind::Paragraph,
                    doc_sha,
                    neighborhoods,
                    block,
                    key,
                    None,
                    paragraph.text.clone(),
                    AlignMetadata {
                        style_id: paragraph.style_id.clone(),
                        table_shape: None,
                        table_index: None,
                        image_digest: None,
                    },
                )
            })
            .collect()
    };
    let paragraphs = {
        let b = paragraph_items(before, &before_sha, &before_neighborhoods);
        let a = paragraph_items(after, &after_sha, &after_neighborhoods);
        diff_collection(
            &b,
            &a,
            &DiffContext {
                target_type: "paragraph",
                before_warnings: &before.warnings,
                after_warnings: &after.warnings,
                before_tables: &[],
                after_tables: &[],
            },
            pruning,
            &mut records,
            &mut lineage,
            &mut warnings,
        )?
    };

    let tables = {
        let before_tables: Vec<&TableBlock> = before.tables().map(|(_, table)| table).collect();
        let after_tables: Vec<&TableBlock> = after.tables().map(|(_, table)| table).collect();
        let table_items = |document: &Document,
                           doc_sha: &Arc<str>,
                           neighborhoods: &BTreeMap<docsight_core::ObjectId, Neighborhood>|
         -> Vec<AlignItem> {
            document
                .tables()
                .enumerate()
                .map(|(table_index, (block, table))| {
                    let canonical_digest = canonical_table_digest(table);
                    let token_text = canonical_table_token_text(table);
                    align_item(
                        TargetKind::Table,
                        doc_sha,
                        neighborhoods,
                        block,
                        token_text,
                        Some(canonical_digest),
                        format!("{}x{}", table.rows, table.columns),
                        AlignMetadata {
                            style_id: None,
                            table_shape: Some((table.rows, table.columns)),
                            table_index: Some(table_index),
                            image_digest: None,
                        },
                    )
                })
                .collect()
        };
        let b = table_items(before, &before_sha, &before_neighborhoods);
        let a = table_items(after, &after_sha, &after_neighborhoods);
        diff_collection(
            &b,
            &a,
            &DiffContext {
                target_type: "table",
                before_warnings: &before.warnings,
                after_warnings: &after.warnings,
                before_tables: &before_tables,
                after_tables: &after_tables,
            },
            pruning,
            &mut records,
            &mut lineage,
            &mut warnings,
        )?
    };

    let figure_items = |document: &Document,
                        doc_sha: &Arc<str>,
                        neighborhoods: &BTreeMap<docsight_core::ObjectId, Neighborhood>|
     -> Vec<AlignItem> {
        document
            .figures()
            .map(|(block, figure)| {
                let relationship = figure.resource_id.as_deref().unwrap_or("<none>");
                let digest = document
                    .resources
                    .iter()
                    .find(|resource| resource.name == relationship)
                    .and_then(|resource| resource.content_sha256.as_deref());
                let digest_label = digest.unwrap_or("<unavailable>");
                let alt_text = figure.alt_text.as_deref().unwrap_or("<none>");
                let caption = figure.caption.as_deref().unwrap_or("<none>");
                let display = match (&figure.caption, &figure.alt_text, &figure.resource_id) {
                    (Some(value), _, _) | (None, Some(value), _) | (None, None, Some(value)) => {
                        value.clone()
                    }
                    (None, None, None) => "unidentified figure".to_owned(),
                };
                let key = normalize_text(&format!(
                    "resource {relationship} digest {digest_label} alt {alt_text} caption {caption}"
                ));
                align_item(
                    TargetKind::Figure,
                    doc_sha,
                    neighborhoods,
                    block,
                    key,
                    None,
                    display,
                    AlignMetadata {
                        style_id: None,
                        table_shape: None,
                        table_index: None,
                        image_digest: digest.map(str::to_owned),
                    },
                )
            })
            .collect()
    };
    let images = {
        let b = figure_items(before, &before_sha, &before_neighborhoods);
        let a = figure_items(after, &after_sha, &after_neighborhoods);
        diff_collection(
            &b,
            &a,
            &DiffContext {
                target_type: "figure",
                before_warnings: &before.warnings,
                after_warnings: &after.warnings,
                before_tables: &[],
                after_tables: &[],
            },
            pruning,
            &mut records,
            &mut lineage,
            &mut warnings,
        )?
    };

    records.sort_by(|left, right| {
        left.target_type.cmp(&right.target_type).then_with(|| {
            left.kind
                .cmp(&right.kind)
                .then_with(|| left.object_id.cmp(&right.object_id))
                .then_with(|| left.description.cmp(&right.description))
        })
    });
    lineage.sort_by(|left, right| {
        left.target_type
            .cmp(&right.target_type)
            .then_with(|| left.status.cmp(&right.status))
            .then_with(|| left.id.cmp(&right.id))
    });

    let total_changes = headings
        .total()
        .saturating_add(paragraphs.total())
        .saturating_add(tables.total())
        .saturating_add(images.total());
    let lineage_ambiguous = u32::try_from(
        lineage
            .iter()
            .filter(|record| record.status == LineageStatus::Ambiguous)
            .count(),
    )
    .map_err(|_| DocsightError::ResourceLimit {
        resource: "lineage ambiguity records".to_owned(),
        limit: u64::from(u32::MAX),
    })?;
    let evidence_limited_changes = u32::try_from(
        records
            .iter()
            .filter(|record| !record.authoritative)
            .count(),
    )
    .map_err(|_| DocsightError::ResourceLimit {
        resource: "evidence-limited semantic changes".to_owned(),
        limit: u64::from(u32::MAX),
    })?;

    Ok(SemanticDiffOutcome {
        semantic: SemanticDiff {
            total_changes,
            headings,
            paragraphs,
            tables,
            images,
            records,
            lineage,
            lineage_ambiguous,
            evidence_limited_changes,
        },
        warnings,
    })
}

fn canonical_table_token_text(table: &TableBlock) -> String {
    let mut cells: Vec<&docsight_core::TableCell> = table.cells.iter().collect();
    cells.sort_by_key(|cell| (cell.row, cell.column, cell.row_span, cell.column_span));
    let mut joined = String::new();
    for cell in cells {
        let normalized = normalize_text(&cell.text);
        if normalized.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push(' ');
        }
        joined.push_str(&normalized);
    }
    joined
}

fn target_kind_tag(target_kind: TargetKind) -> &'static [u8] {
    match target_kind {
        TargetKind::Heading => b"heading",
        TargetKind::Paragraph => b"paragraph",
        TargetKind::Table => b"table",
        TargetKind::Figure => b"figure",
    }
}

#[allow(clippy::too_many_arguments)]
fn align_item(
    target_kind: TargetKind,
    document_sha256: &Arc<str>,
    neighborhoods: &BTreeMap<docsight_core::ObjectId, Neighborhood>,
    block: &Block,
    normalized_key: String,
    explicit_digest: Option<[u8; 32]>,
    display: String,
    metadata: AlignMetadata,
) -> AlignItem {
    let (content_digest, key_digest) = match explicit_digest {
        Some(digest) => (digest, digest),
        None => (
            sha256_tagged(target_kind_tag(target_kind), normalized_key.as_bytes()),
            sha256_bytes(normalized_key.as_bytes()),
        ),
    };
    let key_tokens = sorted_token_hashes(&normalized_key);
    AlignItem {
        target_kind,
        document_sha256: Arc::clone(document_sha256),
        object_id: block.id.to_string(),
        page: block.page,
        bbox: block.bbox,
        source_path: block.source.path.clone(),
        style_id: metadata.style_id,
        table_shape: metadata.table_shape,
        table_index: metadata.table_index,
        image_digest: metadata.image_digest,
        confidence: block.confidence,
        neighborhood: neighborhoods.get(&block.id).cloned().unwrap_or_default(),
        content_digest,
        key_digest,
        key_tokens,
        normalized_key,
        display,
    }
}

fn cached_text_from_block(block: &Block) -> Option<CachedText> {
    let cached = match &block.content {
        BlockContent::Paragraph(b) => cached_text(&b.text),
        BlockContent::Heading(b) => cached_text(&b.text),
        BlockContent::ListItem(b) => cached_text(&b.text),
        BlockContent::Table(t) => cached_text(&canonical_table_token_text(t)),
        BlockContent::Figure(b) => cached_text(
            b.caption
                .as_deref()
                .or(b.alt_text.as_deref())
                .unwrap_or_default(),
        ),
        BlockContent::Shape(b) => cached_text(b.label.as_deref().unwrap_or_default()),
        BlockContent::Note(b) => cached_text(&b.text),
        BlockContent::Unknown(b) => cached_text(b.details.as_deref().unwrap_or_default()),
    };
    (!cached.tokens.is_empty()).then_some(cached)
}

fn document_neighborhoods(document: &Document) -> BTreeMap<docsight_core::ObjectId, Neighborhood> {
    let text: Vec<Option<Arc<CachedText>>> = document
        .blocks
        .iter()
        .map(|block| cached_text_from_block(block).map(Arc::new))
        .collect();
    let mut previous = vec![None; document.blocks.len()];
    let mut last = None;
    for (index, value) in text.iter().enumerate() {
        previous[index] = last.clone();
        if value.is_some() {
            last = value.clone();
        }
    }
    let mut next = vec![None; document.blocks.len()];
    let mut following = None;
    for (index, value) in text.iter().enumerate().rev() {
        next[index] = following.clone();
        if value.is_some() {
            following = value.clone();
        }
    }
    document
        .blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            (
                block.id,
                Neighborhood {
                    previous: previous[index].clone(),
                    next: next[index].clone(),
                },
            )
        })
        .collect()
}

fn diff_evidence(
    before_item: Option<&AlignItem>,
    after_item: Option<&AlignItem>,
    context: &DiffContext<'_>,
) -> Vec<DiffEvidence> {
    let mut evidence = Vec::new();
    append_diagnostic_evidence(
        &mut evidence,
        DiffSide::Before,
        before_item,
        context.before_warnings,
    );
    append_diagnostic_evidence(
        &mut evidence,
        DiffSide::After,
        after_item,
        context.after_warnings,
    );
    append_confidence_evidence(
        &mut evidence,
        DiffSide::Before,
        before_item,
        context.target_type,
    );
    append_confidence_evidence(
        &mut evidence,
        DiffSide::After,
        after_item,
        context.target_type,
    );
    evidence.sort_by(|left, right| {
        left.side
            .cmp(&right.side)
            .then_with(|| left.code.cmp(&right.code))
            .then_with(|| left.object.cmp(&right.object))
            .then_with(|| left.page.cmp(&right.page))
            .then_with(|| left.message.cmp(&right.message))
    });
    evidence.dedup();
    evidence
}

fn append_diagnostic_evidence(
    evidence: &mut Vec<DiffEvidence>,
    side: DiffSide,
    item: Option<&AlignItem>,
    warnings: &[Diagnostic],
) {
    for warning in warnings {
        if !warning_applies(warning, item) {
            continue;
        }
        evidence.push(DiffEvidence {
            side,
            code: warning.code.clone(),
            message: warning.message.clone(),
            effect: warning.effect.clone(),
            object: warning.object.as_ref().map(ToString::to_string),
            page: warning.page,
        });
    }
}

fn warning_applies(warning: &Diagnostic, item: Option<&AlignItem>) -> bool {
    match item {
        Some(item) => match (&warning.object, warning.page) {
            (Some(object), _) => object.as_str() == item.object_id,
            (None, Some(page)) => item.page == Some(page),
            (None, None) => true,
        },
        None => warning.object.is_none() && warning.page.is_none(),
    }
}

fn append_confidence_evidence(
    evidence: &mut Vec<DiffEvidence>,
    side: DiffSide,
    item: Option<&AlignItem>,
    target_type: &str,
) {
    let Some(item) = item else {
        return;
    };
    if item.confidence >= 0.999 {
        return;
    }
    evidence.push(DiffEvidence {
        side,
        code: "LOW_CONFIDENCE_RECONSTRUCTION".to_owned(),
        message: format!(
            "{target_type} {} has reconstruction confidence {:.3}",
            item.object_id, item.confidence
        ),
        effect: "the semantic change is not authoritative without corroborating source or visual evidence"
            .to_owned(),
        object: Some(item.object_id.clone()),
        page: item.page,
    });
}

fn non_empty_text_drift_digest(text: &str) -> Option<[u8; 32]> {
    if text.trim().is_empty() {
        None
    } else {
        Some(sha256_tagged(b"drift:text", text.as_bytes()))
    }
}

fn block_drift_digest(block: &Block) -> Option<[u8; 32]> {
    match &block.content {
        BlockContent::Paragraph(b) => non_empty_text_drift_digest(&b.text),
        BlockContent::Heading(b) => non_empty_text_drift_digest(&b.text),
        BlockContent::ListItem(b) => non_empty_text_drift_digest(&b.text),
        BlockContent::Table(t) => {
            if t.cells.iter().any(|cell| !cell.text.trim().is_empty()) {
                let table_digest = canonical_table_digest(t);
                Some(sha256_tagged(b"drift:table", &table_digest))
            } else {
                None
            }
        }
        BlockContent::Figure(b) => b
            .caption
            .as_deref()
            .or(b.alt_text.as_deref())
            .and_then(non_empty_text_drift_digest),
        BlockContent::Shape(b) => b.label.as_deref().and_then(non_empty_text_drift_digest),
        BlockContent::Note(b) => non_empty_text_drift_digest(&b.text),
        BlockContent::Unknown(b) => b.details.as_deref().and_then(non_empty_text_drift_digest),
    }
}

fn calculate_largest_drift(before: &Document, after: &Document) -> (Option<f32>, Option<u32>) {
    let mut after_ranges: BTreeMap<([u8; 32], u32), (f32, f32)> = BTreeMap::new();
    for block in &after.blocks {
        let (Some(page), Some(bbox)) = (block.page, block.bbox) else {
            continue;
        };
        let Some(digest) = block_drift_digest(block) else {
            continue;
        };
        let y0 = bbox.y0;
        after_ranges
            .entry((digest, page))
            .and_modify(|(minimum, maximum)| {
                *minimum = minimum.min(y0);
                *maximum = maximum.max(y0);
            })
            .or_insert((y0, y0));
    }

    let mut max_drift = 0.0_f32;
    let mut drift_page = None;
    for block in &before.blocks {
        let (Some(page), Some(bbox)) = (block.page, block.bbox) else {
            continue;
        };
        let Some(digest) = block_drift_digest(block) else {
            continue;
        };
        let y0 = bbox.y0;
        let Some((minimum, maximum)) = after_ranges.get(&(digest, page)) else {
            continue;
        };
        let drift = (minimum - y0).abs().max((maximum - y0).abs());
        if drift > max_drift {
            max_drift = drift;
            drift_page = Some(page);
        }
    }

    if max_drift > 0.1 {
        (Some(max_drift), drift_page)
    } else {
        (None, None)
    }
}

const PAGE_SIZE_CHANGED_CODE: &str = "PAGE_SIZE_CHANGED";

pub enum VisualDiffSink<'a> {
    Memory,
    Directory(&'a std::path::Path),
    StagedDirectory(&'a std::path::Path),
}

struct HashingWrite<W> {
    inner: W,
    path: std::path::PathBuf,
    hasher: Sha256,
    bytes: u64,
}

impl<W: std::io::Write> HashingWrite<W> {
    fn new(inner: W, path: std::path::PathBuf) -> Self {
        Self {
            inner,
            path,
            hasher: Sha256::new(),
            bytes: 0,
        }
    }

    fn finish(mut self) -> Result<(u64, String), DocsightError> {
        self.inner.flush().map_err(|source| DocsightError::Io {
            path: self.path,
            source,
        })?;
        let digest = self.hasher.finalize();
        let hex = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok((self.bytes, hex))
    }
}

impl<W: std::io::Write> std::io::Write for HashingWrite<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.bytes = self.bytes.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

enum PagePngWriter<'a> {
    Memory(PngStreamWriter<Vec<u8>>),
    File(PngStreamWriter<HashingWrite<std::io::BufWriter<&'a mut std::fs::File>>>),
}

impl PagePngWriter<'_> {
    fn write_row(&mut self, row: &[u8]) -> Result<(), DocsightError> {
        match self {
            Self::Memory(writer) => writer.write_row(row),
            Self::File(writer) => writer.write_row(row),
        }
    }

    fn finish(
        self,
        page: u32,
        width: u32,
        height: u32,
    ) -> Result<(Option<Vec<u8>>, VisualDiffArtifact), DocsightError> {
        match self {
            Self::Memory(writer) => {
                let png_bytes = writer.finish()?;
                let artifact = VisualDiffArtifact {
                    relative_path: format!("diff_p{page:04}.png"),
                    media_type: "image/png".to_owned(),
                    bytes: u64::try_from(png_bytes.len()).map_err(|_| {
                        DocsightError::ResourceLimit {
                            resource: "visual diff artifact bytes".to_owned(),
                            limit: u64::MAX,
                        }
                    })?,
                    sha256: sha256_hex(&png_bytes),
                    width_px: width,
                    height_px: height,
                };
                Ok((Some(png_bytes), artifact))
            }
            Self::File(writer) => {
                let hashing = writer.finish()?;
                let (bytes, sha256) = hashing.finish()?;
                let artifact = VisualDiffArtifact {
                    relative_path: format!("diff_p{page:04}.png"),
                    media_type: "image/png".to_owned(),
                    bytes,
                    sha256,
                    width_px: width,
                    height_px: height,
                };
                Ok((None, artifact))
            }
        }
    }
}

pub fn diff_visual(
    source_before: &DocumentSource,
    source_after: &DocumentSource,
    doc_before: &Document,
    doc_after: &Document,
    dpi: u16,
    threshold: u8,
    emit_visual_artifacts: bool,
) -> Result<VisualDiff, DocsightError> {
    let (visual, _) = diff_visual_with_passwords(VisualDiffInputs {
        source_before,
        source_after,
        doc_before,
        doc_after,
        dpi,
        threshold,
        emit_visual_artifacts,
        password_before: b"",
        password_after: b"",
        sink: VisualDiffSink::Memory,
    })?;
    Ok(visual)
}

#[allow(clippy::too_many_arguments)]
pub fn diff_visual_to_dir(
    source_before: &DocumentSource,
    source_after: &DocumentSource,
    doc_before: &Document,
    doc_after: &Document,
    dpi: u16,
    threshold: u8,
    output_dir: &std::path::Path,
) -> Result<VisualDiff, DocsightError> {
    std::fs::create_dir_all(output_dir).map_err(|source| DocsightError::Io {
        path: output_dir.to_path_buf(),
        source,
    })?;
    let (visual, _) = diff_visual_with_passwords(VisualDiffInputs {
        source_before,
        source_after,
        doc_before,
        doc_after,
        dpi,
        threshold,
        emit_visual_artifacts: true,
        password_before: b"",
        password_after: b"",
        sink: VisualDiffSink::Directory(output_dir),
    })?;
    Ok(visual)
}

struct VisualDiffInputs<'a> {
    source_before: &'a DocumentSource,
    source_after: &'a DocumentSource,
    doc_before: &'a Document,
    doc_after: &'a Document,
    dpi: u16,
    threshold: u8,
    emit_visual_artifacts: bool,
    password_before: &'a [u8],
    password_after: &'a [u8],
    sink: VisualDiffSink<'a>,
}

struct VisualDiffPreparedInputs<'a> {
    prepared_before: &'a PreparedDocument<'a>,
    prepared_after: &'a PreparedDocument<'a>,
    doc_before: &'a Document,
    doc_after: &'a Document,
    dpi: u16,
    threshold: u8,
    emit_visual_artifacts: bool,
    sink: VisualDiffSink<'a>,
}

fn diff_visual_with_passwords(
    inputs: VisualDiffInputs<'_>,
) -> Result<(VisualDiff, Vec<Diagnostic>), DocsightError> {
    let prepared_before =
        PreparedDocument::open_with_password(inputs.source_before, inputs.password_before)?;
    let prepared_after =
        PreparedDocument::open_with_password(inputs.source_after, inputs.password_after)?;
    let (visual, warnings, _) = diff_visual_prepared(VisualDiffPreparedInputs {
        prepared_before: &prepared_before,
        prepared_after: &prepared_after,
        doc_before: inputs.doc_before,
        doc_after: inputs.doc_after,
        dpi: inputs.dpi,
        threshold: inputs.threshold,
        emit_visual_artifacts: inputs.emit_visual_artifacts,
        sink: inputs.sink,
    })?;
    Ok((visual, warnings))
}

fn diff_visual_prepared(
    inputs: VisualDiffPreparedInputs<'_>,
) -> Result<(VisualDiff, Vec<Diagnostic>, u64), DocsightError> {
    let VisualDiffPreparedInputs {
        prepared_before,
        prepared_after,
        doc_before,
        doc_after,
        dpi,
        threshold,
        emit_visual_artifacts,
        sink,
    } = inputs;
    let mut reason_code_set: BTreeSet<String> = visual_reason_codes(doc_before, doc_after, None)
        .into_iter()
        .collect();
    let mut visual_warnings = Vec::new();
    let pages_before =
        u32::try_from(doc_before.pages.len()).map_err(|_| DocsightError::ResourceLimit {
            resource: "visual diff pages".to_owned(),
            limit: u64::from(u32::MAX),
        })?;
    let pages_after =
        u32::try_from(doc_after.pages.len()).map_err(|_| DocsightError::ResourceLimit {
            resource: "visual diff pages".to_owned(),
            limit: u64::from(u32::MAX),
        })?;
    let max_pages = pages_before.max(pages_after);

    let (largest_drift_pt, largest_drift_page) = calculate_largest_drift(doc_before, doc_after);

    let mut layout_changed_pages = 0_u32;
    let mut changed_area_pixels = 0_u64;
    let mut compared_area_pixels = 0_u64;
    let mut diff_png_encodes = 0_u64;
    let mut page_diffs = Vec::new();

    for p in 1..=max_pages {
        let request = RenderRequest {
            target: RenderTarget::Page { page: p },
            dpi,
        };
        let before_page = if p <= pages_before {
            Some(prepare_page_render(prepared_before, &request)?)
        } else {
            None
        };
        let after_page = if p <= pages_after {
            Some(prepare_page_render(prepared_after, &request)?)
        } else {
            None
        };
        let (width, height) = match (&before_page, &after_page) {
            (Some(before), Some(after)) => (
                before.metadata().width_px.max(after.metadata().width_px),
                before.metadata().height_px.max(after.metadata().height_px),
            ),
            (Some(before), None) => (before.metadata().width_px, before.metadata().height_px),
            (None, Some(after)) => (after.metadata().width_px, after.metadata().height_px),
            (None, None) => {
                return Err(DocsightError::MalformedDocument {
                    message: "visual diff page has no source on either side".to_owned(),
                });
            }
        };
        let total_pixels = u64::from(width)
            .checked_mul(u64::from(height))
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "visual diff pixels".to_owned(),
                limit: u64::MAX,
            })?;
        let scale = 72.0 / f32::from(dpi);
        let mut page_reason_codes = visual_reason_codes(doc_before, doc_after, Some(p));
        struct RenderedPageOutcome {
            changed_pixels: u64,
            changed_regions: Vec<Rect>,
            diff_png: Option<Vec<u8>>,
            artifact: Option<VisualDiffArtifact>,
            size_changed: bool,
            warnings: Vec<Diagnostic>,
        }
        let render_page =
            |mut png_writer: Option<PagePngWriter<'_>>| -> Result<RenderedPageOutcome, DocsightError> {
            let mut local_warnings = Vec::new();
            let mut local_size_changed = false;
            let (changed_pixels, changed_regions) = match (&before_page, &after_page) {
                (Some(before), Some(after)) => {
                    let comparison = compare_visual_pages_banded(
                        before,
                        after,
                        width,
                        height,
                        threshold,
                        scale,
                        png_writer.as_mut(),
                    )?;
                    let size_changed = before.metadata().width_px != after.metadata().width_px
                        || before.metadata().height_px != after.metadata().height_px
                        || (before.metadata().bbox.width() - after.metadata().bbox.width()).abs()
                            > 0.01
                        || (before.metadata().bbox.height() - after.metadata().bbox.height()).abs()
                            > 0.01;
                    if size_changed {
                        local_warnings.push(page_size_changed_warning(
                            p,
                            before.metadata().bbox,
                            (before.metadata().width_px, before.metadata().height_px),
                            after.metadata().bbox,
                            (after.metadata().width_px, after.metadata().height_px),
                            comparison.missing_pixels,
                        ));
                        local_size_changed = true;
                    }
                    (comparison.changed_pixels, comparison.changed_regions)
                }
                (Some(before), None) => {
                    if let Some(writer) = png_writer.as_mut() {
                        write_changed_rows(writer, width, height)?;
                    }
                    (total_pixels, vec![before.metadata().bbox])
                }
                (None, Some(after)) => {
                    if let Some(writer) = png_writer.as_mut() {
                        write_changed_rows(writer, width, height)?;
                    }
                    (total_pixels, vec![after.metadata().bbox])
                }
                (None, None) => {
                    return Err(DocsightError::MalformedDocument {
                        message: "visual diff page has no source on either side".to_owned(),
                    });
                }
            };
            let (diff_png, artifact) = if let Some(writer) = png_writer {
                let (bytes, artifact) = writer.finish(p, width, height)?;
                (bytes, Some(artifact))
            } else {
                (None, None)
            };
            Ok(RenderedPageOutcome {
                changed_pixels,
                changed_regions,
                diff_png,
                artifact,
                size_changed: local_size_changed,
                warnings: local_warnings,
            })
        };
        let rendered = if emit_visual_artifacts {
            match sink {
                VisualDiffSink::Memory => {
                    let writer =
                        PagePngWriter::Memory(PngStreamWriter::new_rgb(Vec::new(), width, height)?);
                    let res = render_page(Some(writer))?;
                    diff_png_encodes = diff_png_encodes.saturating_add(1);
                    res
                }
                VisualDiffSink::Directory(dir) => {
                    let path = dir.join(format!("diff_p{p:04}.png"));
                    let res = write_file_atomic(&path, |file| {
                        let hashing =
                            HashingWrite::new(std::io::BufWriter::new(file), path.clone());
                        let writer =
                            PagePngWriter::File(PngStreamWriter::new_rgb(hashing, width, height)?);
                        render_page(Some(writer))
                    })?;
                    diff_png_encodes = diff_png_encodes.saturating_add(1);
                    res
                }
                VisualDiffSink::StagedDirectory(dir) => {
                    let path = dir.join(format!("diff_p{p:04}.png"));
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .map_err(|source| DocsightError::Io {
                            path: path.clone(),
                            source,
                        })?;
                    let res = {
                        let hashing =
                            HashingWrite::new(std::io::BufWriter::new(&mut file), path.clone());
                        let writer =
                            PagePngWriter::File(PngStreamWriter::new_rgb(hashing, width, height)?);
                        render_page(Some(writer))?
                    };
                    file.sync_all()
                        .map_err(|source| DocsightError::Io { path, source })?;
                    diff_png_encodes = diff_png_encodes.saturating_add(1);
                    res
                }
            }
        } else {
            render_page(None)?
        };
        let RenderedPageOutcome {
            changed_pixels,
            changed_regions,
            diff_png,
            artifact,
            size_changed,
            warnings: local_warnings,
        } = rendered;
        if size_changed {
            visual_warnings.extend(local_warnings);
            if !page_reason_codes
                .iter()
                .any(|code| code == PAGE_SIZE_CHANGED_CODE)
            {
                page_reason_codes.push(PAGE_SIZE_CHANGED_CODE.to_owned());
                page_reason_codes.sort();
            }
            reason_code_set.insert(PAGE_SIZE_CHANGED_CODE.to_owned());
        }
        if changed_pixels > 0 {
            layout_changed_pages = layout_changed_pages.checked_add(1).ok_or_else(|| {
                DocsightError::ResourceLimit {
                    resource: "visually changed pages".to_owned(),
                    limit: u64::from(u32::MAX),
                }
            })?;
        }
        let change_fraction = if total_pixels > 0 {
            changed_pixels as f64 / total_pixels as f64
        } else {
            0.0
        } as f32;
        changed_area_pixels = changed_area_pixels
            .checked_add(changed_pixels)
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "visual diff changed area".to_owned(),
                limit: u64::MAX,
            })?;
        compared_area_pixels = compared_area_pixels
            .checked_add(total_pixels)
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "visual diff compared area".to_owned(),
                limit: u64::MAX,
            })?;
        let page_authoritative = page_reason_codes.is_empty();
        page_diffs.push(PageVisualDiff {
            page: p,
            authoritative: page_authoritative,
            evidence_status: if page_authoritative {
                VisualDiffEvidenceStatus::Exact
            } else {
                VisualDiffEvidenceStatus::EvidenceLimited
            },
            reason_codes: page_reason_codes,
            changed_pixels,
            total_pixels,
            change_fraction,
            changed_regions,
            artifact,
            diff_png,
        });
    }

    let reason_codes: Vec<String> = reason_code_set.into_iter().collect();
    let authoritative = reason_codes.is_empty();
    let evidence_status = if authoritative {
        VisualDiffEvidenceStatus::Exact
    } else {
        VisualDiffEvidenceStatus::EvidenceLimited
    };

    let layout_regression_score = if compared_area_pixels > 0 {
        (changed_area_pixels as f64 / compared_area_pixels as f64) as f32
    } else {
        0.0
    };

    Ok((
        VisualDiff {
            authoritative,
            evidence_status,
            reason_codes,
            dpi,
            threshold,
            pages_before,
            pages_after,
            layout_changed_pages,
            layout_regression_score,
            largest_drift_pt,
            largest_drift_page,
            page_diffs,
        },
        visual_warnings,
        diff_png_encodes,
    ))
}

fn page_size_changed_warning(
    page: u32,
    before_bbox: Rect,
    before_px: (u32, u32),
    after_bbox: Rect,
    after_px: (u32, u32),
    missing_pixels: u64,
) -> Diagnostic {
    Diagnostic {
        code: PAGE_SIZE_CHANGED_CODE.to_owned(),
        severity: docsight_core::DiagnosticSeverity::Warning,
        message: format!(
            "page {page} dimensions changed from {:.2}x{:.2} pt ({}x{} px) to {:.2}x{:.2} pt ({}x{} px); {missing_pixels} pixels exist on only one page",
            before_bbox.width(),
            before_bbox.height(),
            before_px.0,
            before_px.1,
            after_bbox.width(),
            after_bbox.height(),
            after_px.0,
            after_px.1,
        ),
        effect: "out-of-bounds pixels are counted as changed instead of filled with white; page comparison covers mismatched canvas dimensions".to_owned(),
        object: None,
        page: Some(page),
        occurrences: None,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn visual_reason_codes(before: &Document, after: &Document, page: Option<u32>) -> Vec<String> {
    before
        .warnings
        .iter()
        .chain(after.warnings.iter())
        .filter(|warning| page.is_none() || warning.page.is_none() || warning.page == page)
        .map(|warning| warning.code.clone())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

struct VisualPageComparison {
    changed_pixels: u64,
    missing_pixels: u64,
    changed_regions: Vec<Rect>,
}

fn compare_visual_pages_banded(
    before: &docsight_render::PreparedPageRender<'_>,
    after: &docsight_render::PreparedPageRender<'_>,
    width: u32,
    height: u32,
    threshold: u8,
    scale: f32,
    mut png_writer: Option<&mut PagePngWriter<'_>>,
) -> Result<VisualPageComparison, DocsightError> {
    let band_height = DEFAULT_BAND_HEIGHT.min(height.max(1));
    let before_w = before.metadata().width_px;
    let before_h = before.metadata().height_px;
    let after_w = after.metadata().width_px;
    let after_h = after.metadata().height_px;
    let mut before_session = before.band_session(band_height)?;
    let mut after_session = after.band_session(band_height)?;
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(3))
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "visual diff raster bytes".to_owned(),
            limit: u64::from(u32::MAX) * 3,
        })?;
    let mut diff_row = if png_writer.is_some() {
        vec![245_u8; row_bytes]
    } else {
        Vec::new()
    };
    let mut changed_pixels = 0_u64;
    let mut missing_pixels = 0_u64;
    let mut min_x_pt = f32::INFINITY;
    let mut min_y_pt = f32::INFINITY;
    let mut max_x_pt = f32::NEG_INFINITY;
    let mut max_y_pt = f32::NEG_INFINITY;
    let before_stride = before_w as usize * 3;
    let after_stride = after_w as usize * 3;
    let mut y0 = 0_u32;
    while y0 < height {
        let active_h = band_height.min(height - y0);
        let before_band = if y0 < before_h {
            Some(before_session.render_band(y0, active_h.min(before_h - y0))?)
        } else {
            None
        };
        let after_band = if y0 < after_h {
            Some(after_session.render_band(y0, active_h.min(after_h - y0))?)
        } else {
            None
        };
        for local_y in 0..active_h {
            let y = y0 + local_y;
            let before_row = before_band.and_then(|band| {
                if y < before_h {
                    let start = local_y as usize * before_stride;
                    band.get(start..start + before_stride)
                } else {
                    None
                }
            });
            let after_row = after_band.and_then(|band| {
                if y < after_h {
                    let start = local_y as usize * after_stride;
                    band.get(start..start + after_stride)
                } else {
                    None
                }
            });
            for x in 0..width {
                let before_rgb = before_row.and_then(|row| {
                    if x < before_w {
                        let idx = x as usize * 3;
                        Some((row[idx], row[idx + 1], row[idx + 2]))
                    } else {
                        None
                    }
                });
                let after_rgb = after_row.and_then(|row| {
                    if x < after_w {
                        let idx = x as usize * 3;
                        Some((row[idx], row[idx + 1], row[idx + 2]))
                    } else {
                        None
                    }
                });
                let (changed, subdued_gray) = match (before_rgb, after_rgb) {
                    (Some(before_px), Some(after_px)) => {
                        let difference = before_px
                            .0
                            .abs_diff(after_px.0)
                            .max(before_px.1.abs_diff(after_px.1))
                            .max(before_px.2.abs_diff(after_px.2));
                        let gray = ((u16::from(before_px.0)
                            + u16::from(before_px.1)
                            + u16::from(before_px.2))
                            / 3) as u8;
                        (difference > threshold, Some(220 + (gray / 8)))
                    }
                    _ => {
                        missing_pixels = missing_pixels.checked_add(1).ok_or_else(|| {
                            DocsightError::ResourceLimit {
                                resource: "missing visual diff pixels".to_owned(),
                                limit: u64::MAX,
                            }
                        })?;
                        (true, None)
                    }
                };
                if changed {
                    changed_pixels = changed_pixels.checked_add(1).ok_or_else(|| {
                        DocsightError::ResourceLimit {
                            resource: "changed visual diff pixels".to_owned(),
                            limit: u64::MAX,
                        }
                    })?;
                    if !diff_row.is_empty() {
                        let idx = x as usize * 3;
                        diff_row[idx] = 235;
                        diff_row[idx + 1] = 40;
                        diff_row[idx + 2] = 40;
                    }
                    let x_pt = x as f32 * scale;
                    let y_pt = y as f32 * scale;
                    min_x_pt = min_x_pt.min(x_pt);
                    min_y_pt = min_y_pt.min(y_pt);
                    max_x_pt = max_x_pt.max(x_pt);
                    max_y_pt = max_y_pt.max(y_pt);
                } else if !diff_row.is_empty() {
                    let value = subdued_gray.unwrap_or(245);
                    let idx = x as usize * 3;
                    diff_row[idx] = value;
                    diff_row[idx + 1] = value;
                    diff_row[idx + 2] = value;
                }
            }
            if let Some(writer) = png_writer.as_deref_mut() {
                writer.write_row(&diff_row)?;
            }
        }
        y0 += active_h;
    }
    let regions = if changed_pixels == 0 {
        Vec::new()
    } else {
        vec![Rect::new(
            min_x_pt,
            min_y_pt,
            max_x_pt.max(min_x_pt + 1.0),
            max_y_pt.max(min_y_pt + 1.0),
        )?]
    };
    Ok(VisualPageComparison {
        changed_pixels,
        missing_pixels,
        changed_regions: regions,
    })
}

fn write_changed_rows(
    writer: &mut PagePngWriter<'_>,
    width: u32,
    height: u32,
) -> Result<(), DocsightError> {
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(3))
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "visual diff raster bytes".to_owned(),
            limit: u64::from(u32::MAX) * 3,
        })?;
    let mut row = vec![0_u8; row_bytes];
    for pixel in row.chunks_exact_mut(3) {
        pixel[0] = 235;
        pixel[1] = 40;
        pixel[2] = 40;
    }
    for _ in 0..height {
        writer.write_row(&row)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_counter_totals_and_formats() {
        let counter = ChangeCounter {
            added: 1,
            removed: 0,
            modified: 2,
            moved: 0,
        };
        assert_eq!(counter.total(), 3);
        assert_eq!(counter.format_images(), "+1 / -0 / changed 2 / moved 0");
        assert_eq!(counter.format_tables(), "+1 / -0 / modified 2 / moved 0");

        let mod_only = ChangeCounter {
            added: 0,
            removed: 0,
            modified: 2,
            moved: 0,
        };
        assert_eq!(mod_only.format_tables(), "2 modified / 0 moved");
    }

    #[test]
    fn diff_summary_formats_like_specification() {
        let summary = DiffSummary {
            pages_before: 12,
            pages_after: 13,
            semantic_changes: 18,
            layout_changed_pages: 7,
            largest_drift_pt: Some(41.2),
            largest_drift_page: Some(6),
            images: ChangeCounter {
                added: 1,
                removed: 0,
                modified: 0,
                moved: 0,
            },
            tables: ChangeCounter {
                added: 0,
                removed: 0,
                modified: 2,
                moved: 0,
            },
            lineage_ambiguous: 2,
            evidence_limited_changes: 3,
            warnings: vec!["footer on page 13 overlaps body by 6.4 pt".into()],
        };

        let formatted = summary.format_summary();
        assert!(formatted.contains("Pages              12 → 13"));
        assert!(formatted.contains("Semantic changes   18"));
        assert!(formatted.contains("Layout changes     7 pages"));
        assert!(formatted.contains("Largest drift      page 6, 41.2 pt vertical"));
        assert!(formatted.contains("Images             +1 / -0 / changed 0"));
        assert!(formatted.contains("Tables             2 modified / 0 moved"));
        assert!(formatted.contains("Lineage ambiguous"));
        assert!(formatted.contains("Evidence-limited"));
        assert!(formatted.contains("Warnings           footer on page 13 overlaps body by 6.4 pt"));
    }
}

#[cfg(test)]
mod m13_lineage_tests {
    use super::{
        AlignItem, CandidatePruningLimits, ChangeKind, LineageStatus, MatchedPair, Neighborhood,
        PairSignals, TargetKind, align_items, ambiguous_lineage, diff_semantic,
        diff_semantic_with_pruning, moved_exact_pairs, normalize_text, sha256_bytes, sha256_tagged,
        sorted_token_hashes, text_similarity,
    };
    use docsight_core::{
        Block, BlockContent, BlockKind, Document, DocumentFormat, DocumentMetadata, IrVersion,
        LayoutFlags, ObjectId, Page, ParagraphBlock, Rect, Section, SourceSpan, TableBlock,
        TableCell, TrackedChanges,
    };
    use std::collections::BTreeSet;
    use std::sync::Arc;

    fn item(key: &str) -> AlignItem {
        item_with(&format!("obj_{key}"), &format!("source/{key}"), key)
    }

    fn item_with(object_id: &str, source_path: &str, key: &str) -> AlignItem {
        let normalized = normalize_text(key);
        let tokens = sorted_token_hashes(&normalized);
        AlignItem {
            target_kind: TargetKind::Paragraph,
            document_sha256: Arc::from("a".repeat(64)),
            object_id: object_id.to_owned(),
            page: Some(1),
            bbox: None,
            source_path: source_path.to_owned(),
            style_id: Some("Normal".to_owned()),
            table_shape: None,
            table_index: None,
            image_digest: None,
            confidence: 1.0,
            neighborhood: Neighborhood::default(),
            content_digest: sha256_tagged(b"paragraph", normalized.as_bytes()),
            key_digest: sha256_bytes(normalized.as_bytes()),
            key_tokens: tokens,
            normalized_key: normalized,
            display: key.to_owned(),
        }
    }

    fn quadratic_lis_len(pairs: &[MatchedPair]) -> usize {
        let before_indices: Vec<usize> = pairs
            .iter()
            .filter(|pair| pair.exact)
            .map(|pair| pair.before_index)
            .collect();
        if before_indices.is_empty() {
            return 0;
        }
        let mut lengths = vec![1_usize; before_indices.len()];
        for current in (0..before_indices.len()).rev() {
            for earlier in (current + 1)..before_indices.len() {
                if before_indices[earlier] > before_indices[current]
                    && lengths[earlier] + 1 > lengths[current]
                {
                    lengths[current] = lengths[earlier] + 1;
                }
            }
        }
        lengths.into_iter().max().unwrap_or(0)
    }

    fn synthetic_pair(before_index: usize, after_index: usize, exact: bool) -> MatchedPair {
        MatchedPair {
            before_index,
            after_index,
            exact,
            signals: PairSignals {
                exact,
                normalized_text: Some(1.0),
                source_path: Some(1.0),
                style: None,
                geometry: None,
                table_shape: None,
                image_digest: None,
                neighborhood: None,
                object_confidence: 1.0,
                score: 1.0,
            },
        }
    }

    fn paragraph_doc(digest_char: char, doc_id: &str, texts: &[String]) -> Document {
        let digest = digest_char.to_string().repeat(64);
        let mut blocks = Vec::with_capacity(texts.len());
        for (index, text) in texts.iter().enumerate() {
            let path = format!("/body/p[{}]", index + 1);
            blocks.push(Block {
                id: ObjectId::new("p", &digest, &path).unwrap_or(ObjectId::EMPTY),
                kind: BlockKind::Paragraph,
                page: Some(1),
                bbox: Rect::new(50.0, index as f32 * 14.0, 500.0, index as f32 * 14.0 + 12.0).ok(),
                z_index: 0,
                reading_order: (index + 1) as u32,
                source: SourceSpan::new(path),
                confidence: 1.0,
                flags: LayoutFlags::default(),
                format: Default::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Paragraph(ParagraphBlock {
                    text: text.clone(),
                    style_id: Some("Normal".to_owned()),
                }),
            });
        }
        build_doc(doc_id, digest, blocks)
    }

    fn table_doc(digest_char: char, doc_id: &str, table: TableBlock) -> Document {
        let digest = digest_char.to_string().repeat(64);
        let block = Block {
            id: ObjectId::new("tbl", &digest, "/body/tbl[1]").unwrap_or(ObjectId::EMPTY),
            kind: BlockKind::Table,
            page: Some(1),
            bbox: Rect::new(50.0, 50.0, 400.0, 200.0).ok(),
            z_index: 0,
            reading_order: 1,
            source: SourceSpan::new("/body/tbl[1]"),
            confidence: 1.0,
            flags: LayoutFlags::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: BlockContent::Table(table),
        };
        build_doc(doc_id, digest, vec![block])
    }

    fn build_doc(doc_id: &str, digest: String, blocks: Vec<Block>) -> Document {
        let last_block_id = blocks.last().map(|block| block.id);
        let block_ids = blocks.iter().map(|block| block.id).collect();
        Document {
            version: IrVersion::current(),
            id: doc_id.to_owned(),
            sha256: digest.clone(),
            format: DocumentFormat::Docx,
            size_bytes: 1,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: vec![Section {
                id: ObjectId::new("sec", &digest, "/body/sect[1]").unwrap_or(ObjectId::EMPTY),
                section_index: 1,
                page_width_pt: Some(595.0),
                page_height_pt: Some(842.0),
                margin_top_pt: Some(72.0),
                margin_right_pt: Some(72.0),
                margin_bottom_pt: Some(72.0),
                margin_left_pt: Some(72.0),
                header_text: None,
                footer_text: None,
                start: Default::default(),
                title_page: false,
                even_and_odd_headers: false,
                header_distance_pt: None,
                footer_distance_pt: None,
                columns: 1,
                column_spacing_pt: None,
                column_widths_pt: None,
                column_spacings_pt: None,
                gutter_pt: 0.0,
                page_number_start: None,
                page_number_format: None,
                headers_footers: Vec::new(),
                last_block_id,
            }],
            pages: vec![Page {
                number: 1,
                width_pt: 595.0,
                height_pt: 842.0,
                rotation: 0,
                user_unit: 1.0,
                section_index: Some(1),
                block_ids,
                continued_block_ids: Vec::new(),
                overlays: Vec::new(),
            }],
            blocks,
            resources: Vec::new(),
            links: Vec::new(),
            comments: Vec::new(),
            tracked_changes: TrackedChanges::default(),
            warnings: Vec::new(),
            outlines: Vec::new(),
            page_labels: Vec::new(),
            structure_tree: Vec::new(),
            form_fields: Vec::new(),
            xmp_metadata: None,
            attachments: Vec::new(),
            bookmarks: Vec::new(),
            font_table: Vec::new(),
            custom_xml_parts: Vec::new(),
        }
    }

    fn cell(row: u32, column: u32, row_span: u32, column_span: u32, text: &str) -> TableCell {
        TableCell {
            id: ObjectId::new("cell", "0", &format!("r{row}c{column}")).unwrap_or(ObjectId::EMPTY),
            row,
            column,
            row_span,
            column_span,
            bbox: None,
            page: None,
            continuations: Vec::new(),
            format: Default::default(),
            text: text.to_owned(),
            blocks: Vec::new(),
            source: SourceSpan::new(format!("table::cell[{row},{column}]")),
        }
    }

    #[test]
    fn single_insertion_does_not_cascade_into_modifications() {
        let before = vec![item("alpha"), item("beta"), item("gamma")];
        let after = vec![
            item("alpha"),
            item("new entry"),
            item("beta"),
            item("gamma"),
        ];
        let alignment = align_items(&before, &after, "paragraph");
        let stable = moved_exact_pairs(&alignment.pairs);
        assert!(alignment.ambiguities.is_empty());
        assert_eq!(alignment.pairs.len(), 3);
        let moved = alignment
            .pairs
            .iter()
            .enumerate()
            .filter(|(position, _)| !stable.contains(position))
            .count();
        assert_eq!(
            moved, 0,
            "exact matches must stay stable across an insertion"
        );
        assert!(text_similarity("beta", "new entry") < 0.6);
    }

    #[test]
    fn reordered_exact_matches_are_detected_as_moved() {
        let before = vec![item("alpha"), item("beta"), item("gamma")];
        let after = vec![item("gamma"), item("alpha"), item("beta")];
        let alignment = align_items(&before, &after, "paragraph");
        let stable = moved_exact_pairs(&alignment.pairs);
        assert!(alignment.ambiguities.is_empty());
        assert_eq!(alignment.pairs.len(), 3);
        assert!(
            stable.len() < 3,
            "at least one pair must be flagged as moved"
        );
    }

    #[test]
    fn similarity_matches_modified_pairs_with_score() {
        let before = vec![item("revenue increased by twenty percent")];
        let after = vec![item("revenue increased by twenty five percent")];
        let alignment = align_items(&before, &after, "paragraph");
        assert!(alignment.ambiguities.is_empty());
        assert_eq!(alignment.pairs.len(), 1);
        assert!(!alignment.pairs[0].exact);
        assert!(alignment.pairs[0].signals.score >= 0.6);
        assert!(alignment.pairs[0].signals.score < 1.0);
    }

    #[test]
    fn identical_candidates_are_exposed_as_ambiguous_lineage() {
        let before = vec![
            item_with("before_a", "source/shared", "duplicate paragraph"),
            item_with("before_b", "source/shared", "duplicate paragraph"),
        ];
        let after = vec![
            item_with("after_a", "source/shared", "duplicate paragraph"),
            item_with("after_b", "source/shared", "duplicate paragraph"),
            item_with("after_c", "source/shared", "duplicate paragraph"),
        ];
        let alignment = align_items(&before, &after, "paragraph");
        assert!(alignment.pairs.is_empty());
        assert_eq!(alignment.ambiguities.len(), 1);
        let record = ambiguous_lineage("paragraph", &alignment.ambiguities[0], &before, &after);
        assert_eq!(record.status, LineageStatus::Ambiguous);
        assert_eq!(record.candidates.len(), 3);
        assert!(record.before_object.is_some());
        assert!(record.after_object.is_none());
    }

    #[test]
    fn identical_copies_present_equally_often_pair_in_document_order() {
        let before = vec![
            item_with("before_a", "source/shared", "repeated heading"),
            item("unique paragraph"),
            item_with("before_b", "source/shared", "repeated heading"),
        ];
        let after = vec![
            item_with("after_a", "source/shared", "repeated heading"),
            item("unique paragraph"),
            item_with("after_b", "source/shared", "repeated heading"),
        ];
        let alignment = align_items(&before, &after, "paragraph");
        assert!(alignment.ambiguities.is_empty());
        let pairs: Vec<(usize, usize, bool)> = alignment
            .pairs
            .iter()
            .map(|pair| (pair.before_index, pair.after_index, pair.exact))
            .collect();
        assert_eq!(pairs, vec![(0, 0, true), (1, 1, true), (2, 2, true)]);
        assert_eq!(moved_exact_pairs(&alignment.pairs).len(), 3);
    }

    #[test]
    fn a_moved_object_between_identical_copies_is_still_detected() {
        let before = vec![
            item_with("before_a", "source/shared", "repeated heading"),
            item("moving paragraph"),
            item_with("before_b", "source/shared", "repeated heading"),
            item("anchor paragraph"),
        ];
        let after = vec![
            item_with("after_a", "source/shared", "repeated heading"),
            item_with("after_b", "source/shared", "repeated heading"),
            item("anchor paragraph"),
            item("moving paragraph"),
        ];
        let alignment = align_items(&before, &after, "paragraph");
        assert!(alignment.ambiguities.is_empty());
        assert_eq!(alignment.pairs.len(), 4);
        assert!(moved_exact_pairs(&alignment.pairs).len() < 4);
    }

    #[test]
    fn moved_exact_pairs_matches_quadratic_dp_oracle() {
        let cases: Vec<Vec<(usize, bool)>> = vec![
            vec![],
            vec![(0, true)],
            vec![(0, false)],
            vec![(0, true), (1, true), (2, true), (3, true)],
            vec![(3, true), (2, true), (1, true), (0, true)],
            vec![(2, true), (1, true), (3, true)],
            vec![
                (3, true),
                (1, true),
                (2, true),
                (0, true),
                (4, true),
                (2, true),
            ],
            vec![
                (0, true),
                (5, false),
                (2, true),
                (1, true),
                (3, true),
                (4, false),
            ],
            vec![(1, true), (1, true), (1, true)],
            vec![(4, true), (0, true), (3, true), (1, true), (2, true)],
        ];
        let mut all_cases = cases;
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        for len in 1..=60_usize {
            let mut entries = Vec::with_capacity(len);
            for _ in 0..len {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let value = ((seed >> 33) as usize) % (len / 2 + 2);
                let exact = ((seed >> 16) & 3) != 0;
                entries.push((value, exact));
            }
            all_cases.push(entries);
        }
        for case in all_cases {
            let pairs: Vec<MatchedPair> = case
                .into_iter()
                .enumerate()
                .map(|(after_index, (before_index, exact))| {
                    synthetic_pair(before_index, after_index, exact)
                })
                .collect();
            let stable = moved_exact_pairs(&pairs);
            let repeated = moved_exact_pairs(&pairs);
            assert_eq!(stable, repeated);
            assert_eq!(stable.len(), quadratic_lis_len(&pairs));
            let mut last_before = None;
            for pos in stable {
                assert!(pairs[pos].exact);
                if let Some(prev) = last_before {
                    assert!(pairs[pos].before_index > prev);
                }
                last_before = Some(pairs[pos].before_index);
            }
        }
    }

    #[test]
    fn semantic_diff_1000_overlapping_moved_edited_near_duplicate_is_deterministic()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut before_texts = Vec::with_capacity(1_000);
        let mut after_texts = Vec::with_capacity(1_000);

        for index in 0..640_usize {
            let line = format!("ledger entry item-{index:04} confirmed by north branch office");
            before_texts.push(line.clone());
            after_texts.push(line);
        }

        let moved_lines: Vec<String> = (640..800_usize)
            .map(|index| format!("dispatch note item-{index:04} scheduled for regional courier"))
            .collect();
        before_texts.extend(moved_lines.iter().cloned());
        after_texts.extend(moved_lines.iter().rev().take(40).cloned());
        after_texts.extend(moved_lines.iter().take(120).cloned());

        for index in 800..940_usize {
            before_texts.push(format!(
                "audit memorandum ref-{index:04} reviewed balance sheet values for quarterly closing"
            ));
            after_texts.push(format!(
                "audit memorandum ref-{index:04} approved balance sheet values for quarterly closing"
            ));
        }

        for group in 0..10_usize {
            let clause = format!("standard warranty notice clause-{group:02} applies globally");
            before_texts.push(clause.clone());
            before_texts.push(clause.clone());
            after_texts.push(clause.clone());
            after_texts.push(clause.clone());
            after_texts.push(clause);
        }

        for index in 0..40_usize {
            before_texts.push(format!(
                "retired catalog entry removed-{index:04} archived permanently"
            ));
        }
        for index in 0..30_usize {
            after_texts.push(format!(
                "fresh catalog entry inserted-{index:04} awaiting verification"
            ));
        }

        let before = paragraph_doc('a', "doc_before", &before_texts);
        let after = paragraph_doc('b', "doc_after", &after_texts);

        let first = diff_semantic(&before, &after)?;
        let second = diff_semantic(&before, &after)?;
        let first_json = serde_json::to_vec(&first.semantic)?;
        let second_json = serde_json::to_vec(&second.semantic)?;
        assert_eq!(first_json, second_json);

        let semantic = first.semantic;
        assert_eq!(semantic.paragraphs.modified, 140);
        assert!(semantic.paragraphs.moved > 0);
        assert!(semantic.lineage_ambiguous >= 10);
        assert!(semantic.paragraphs.added >= 30);
        assert!(semantic.paragraphs.removed >= 40);
        assert!(
            semantic
                .lineage
                .iter()
                .any(|record| record.status == LineageStatus::Matched)
        );
        assert!(
            semantic
                .lineage
                .iter()
                .any(|record| record.status == LineageStatus::Ambiguous)
        );
        Ok(())
    }

    #[test]
    fn table_diff_detects_shifted_column_empty_cell_span_and_delimiters()
    -> Result<(), Box<dyn std::error::Error>> {
        let base_table = TableBlock {
            rows: 2,
            columns: 2,
            header_rows: 1,
            cells: vec![cell(0, 0, 1, 1, "Alpha"), cell(0, 1, 1, 1, "Beta")],
            column_widths_pt: None,
            row_heights_pt: Vec::new(),
            cant_split_rows: Vec::new(),
            detector: None,
        };
        let variants = [
            TableBlock {
                rows: 2,
                columns: 2,
                header_rows: 1,
                cells: vec![cell(0, 1, 1, 1, "Alpha"), cell(1, 1, 1, 1, "Beta")],
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            },
            TableBlock {
                rows: 2,
                columns: 2,
                header_rows: 1,
                cells: vec![
                    cell(0, 0, 1, 1, "Alpha"),
                    cell(0, 1, 1, 1, "Beta"),
                    cell(1, 0, 1, 1, ""),
                ],
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            },
            TableBlock {
                rows: 2,
                columns: 2,
                header_rows: 1,
                cells: vec![cell(0, 0, 2, 1, "Alpha"), cell(0, 1, 1, 1, "Beta")],
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            },
            TableBlock {
                rows: 2,
                columns: 2,
                header_rows: 1,
                cells: vec![cell(0, 0, 1, 2, "Alpha"), cell(0, 1, 1, 1, "Beta")],
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            },
            TableBlock {
                rows: 2,
                columns: 2,
                header_rows: 1,
                cells: vec![cell(0, 0, 1, 1, "Alpha\tBeta"), cell(0, 1, 1, 1, "")],
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            },
            TableBlock {
                rows: 2,
                columns: 2,
                header_rows: 1,
                cells: vec![cell(0, 0, 1, 1, "Alpha\nBeta")],
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            },
        ];
        let before = table_doc('c', "doc_tbl_before", base_table);
        for variant in variants {
            let after = table_doc('d', "doc_tbl_after", variant);
            let outcome = diff_semantic(&before, &after)?;
            assert_eq!(outcome.semantic.tables.modified, 1);
            assert_eq!(outcome.semantic.tables.added, 0);
            assert_eq!(outcome.semantic.tables.removed, 0);
            let record = outcome
                .semantic
                .records
                .iter()
                .find(|entry| entry.target_type == "table")
                .ok_or("table change record missing")?;
            assert_eq!(record.kind, ChangeKind::Modified);
            let table_diff = record.table_diff.as_ref().ok_or("table_diff missing")?;
            assert!(!table_diff.deltas.is_empty());
        }
        Ok(())
    }

    #[test]
    fn dense_bucket_pruning_emits_typed_warning() -> Result<(), Box<dyn std::error::Error>> {
        let exact_before: Vec<String> = (0..80).map(|_| "identical clause".to_owned()).collect();
        let exact_after: Vec<String> = (0..81).map(|_| "identical clause".to_owned()).collect();
        let exact_outcome = diff_semantic(
            &paragraph_doc('e', "doc_dense_before", &exact_before),
            &paragraph_doc('f', "doc_dense_after", &exact_after),
        )?;
        assert!(
            !exact_outcome
                .warnings
                .iter()
                .any(|warning| warning.code == "DIFF_CANDIDATE_PRUNED")
        );
        assert_eq!(exact_outcome.semantic.lineage_ambiguous, 1);
        let exact_group = exact_outcome
            .semantic
            .lineage
            .iter()
            .find(|record| record.status == LineageStatus::Ambiguous)
            .ok_or("exact ambiguity group missing")?;
        assert_eq!(exact_group.candidates.len(), 81);

        let fuzzy_before: Vec<String> = (0..140)
            .map(|index| format!("shared template alpha beta gamma delta a{index:03}"))
            .collect();
        let fuzzy_after: Vec<String> = (0..140)
            .map(|index| format!("shared template alpha beta gamma delta b{index:03}"))
            .collect();
        let default_fuzzy_outcome = diff_semantic(
            &paragraph_doc('1', "doc_fuzzy_before", &fuzzy_before),
            &paragraph_doc('2', "doc_fuzzy_after", &fuzzy_after),
        )?;
        assert!(
            !default_fuzzy_outcome
                .warnings
                .iter()
                .any(|warning| warning.code == "DIFF_CANDIDATE_PRUNED")
        );

        let fuzzy_outcome = diff_semantic_with_pruning(
            &paragraph_doc('1', "doc_fuzzy_before", &fuzzy_before),
            &paragraph_doc('2', "doc_fuzzy_after", &fuzzy_after),
            Some(CandidatePruningLimits {
                max_inverted_posting_len: 128,
                max_dense_neighbor_window: 8,
                max_candidates_per_item: 64,
            }),
        )?;
        assert!(
            fuzzy_outcome
                .warnings
                .iter()
                .any(|warning| warning.code == "DIFF_CANDIDATE_PRUNED")
        );
        let pruned_tokens: BTreeSet<&str> = fuzzy_outcome
            .warnings
            .iter()
            .filter(|warning| warning.code == "DIFF_CANDIDATE_PRUNED")
            .map(|warning| warning.code.as_str())
            .collect();
        assert_eq!(pruned_tokens.len(), 1);
        Ok(())
    }

    #[test]
    fn change_kind_covers_moved() {
        assert_eq!(ChangeKind::Moved.to_string(), "moved");
    }
}

#[cfg(test)]
mod package_security_tests {
    use super::diff_package;
    use docsight_core::{DocsightError, DocumentSource};

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0_u32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    fn forge_crc32_suffix(prefix: &[u8], target_crc: u32) -> Vec<u8> {
        let target_state = target_crc ^ !0_u32;
        let current_state = crc32(prefix) ^ !0_u32;
        let mut s = target_state;
        for _ in 0..32 {
            s = if s & 0x8000_0000 != 0 {
                ((s ^ 0xedb8_8320) << 1) | 1
            } else {
                s << 1
            };
        }
        let patch = s ^ current_state;
        let mut out = prefix.to_vec();
        out.extend_from_slice(&patch.to_le_bytes());
        out
    }

    fn stored_docx(extra_name: &str, extra_bytes: &[u8]) -> Vec<u8> {
        let content_types = b"<Types/>".as_slice();
        let document = b"<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p/></w:body></w:document>".as_slice();
        let entries = [
            ("[Content_Types].xml", content_types),
            ("word/document.xml", document),
            (extra_name, extra_bytes),
        ];
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, data) in entries {
            let name_bytes = name.as_bytes();
            let crc = crc32(data);
            let len = data.len() as u32;
            let offset = out.len() as u32;
            let name_len = name_bytes.len() as u16;
            out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
            out.extend_from_slice(&20_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            cd.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
            cd.extend_from_slice(&20_u16.to_le_bytes());
            cd.extend_from_slice(&20_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&name_len.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u32.to_le_bytes());
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        let count = entries.len() as u16;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out
    }

    #[test]
    fn detects_same_size_same_crc32_modification_via_sha256()
    -> Result<(), Box<dyn std::error::Error>> {
        let first_payload = b"alpha-01\x00\x00\x00\x00".to_vec();
        let second_payload = forge_crc32_suffix(b"bravo-02", crc32(&first_payload));
        assert_eq!(first_payload.len(), second_payload.len());
        assert_eq!(crc32(&first_payload), crc32(&second_payload));
        assert_ne!(first_payload, second_payload);

        let before = DocumentSource::from_bytes(stored_docx("custom/note.bin", &first_payload))?;
        let after = DocumentSource::from_bytes(stored_docx("custom/note.bin", &second_payload))?;
        let diff = diff_package(&before, &after)?;
        assert_eq!(diff.modified_parts, vec!["custom/note.bin"]);
        assert!(diff.added_parts.is_empty());
        assert!(diff.removed_parts.is_empty());
        Ok(())
    }

    #[test]
    fn diff_package_enforces_unified_opc_security_boundary()
    -> Result<(), Box<dyn std::error::Error>> {
        let root =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/adversarial");
        let bomb =
            DocumentSource::from_bytes(std::fs::read(root.join("docx_spoofed_ratio_bomb.docx"))?)?;
        assert!(matches!(
            diff_package(&bomb, &bomb),
            Err(DocsightError::ResourceLimit { .. })
        ));
        let case_dup =
            DocumentSource::from_bytes(std::fs::read(root.join("docx_case_collision.docx"))?)?;
        assert!(matches!(
            diff_package(&case_dup, &case_dup),
            Err(DocsightError::MalformedDocument { .. })
        ));
        let encoded =
            DocumentSource::from_bytes(std::fs::read(root.join("docx_encoded_traversal.docx"))?)?;
        assert!(matches!(
            diff_package(&encoded, &encoded),
            Err(DocsightError::MalformedDocument { .. })
        ));
        Ok(())
    }
}

#[cfg(test)]
mod visual_session_tests {
    use super::{VisualDiffPreparedInputs, diff_visual_prepared};
    use docsight_core::{DocsightError, DocumentSource};
    use docsight_render::PreparedDocument;

    fn build_three_page_pdf(rect_width: u32) -> Vec<u8> {
        let content = format!("q 0 0 0 rg 10 10 {rect_width} 20 re f Q").into_bytes();
        let objects = [
            ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
            (
                "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".to_owned(),
                None,
            ),
            (
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 80 80] /Resources << >> /Contents 6 0 R >>".to_owned(),
                None,
            ),
            (
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 80 80] /Resources << >> /Contents 6 0 R >>".to_owned(),
                None,
            ),
            (
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 80 80] /Resources << >> /Contents 6 0 R >>".to_owned(),
                None,
            ),
            (format!("<< /Length {} >>", content.len()), Some(content)),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (index, (header, stream)) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            match stream {
                Some(bytes) => {
                    pdf.extend_from_slice(
                        format!("{} 0 obj\n{header}\nstream\n", index + 1).as_bytes(),
                    );
                    pdf.extend_from_slice(bytes);
                    pdf.extend_from_slice(b"\nendstream\nendobj\n");
                }
                None => {
                    pdf.extend_from_slice(
                        format!("{} 0 obj\n{header}\nendobj\n", index + 1).as_bytes(),
                    );
                }
            }
        }
        let xref = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for offset in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn multipage_visual_diff_reuses_prepared_documents_and_skips_png_when_disabled()
    -> Result<(), DocsightError> {
        let before_source = DocumentSource::from_bytes(build_three_page_pdf(10))?;
        let after_source = DocumentSource::from_bytes(build_three_page_pdf(30))?;

        let prepared_before = PreparedDocument::open(&before_source, None)?;
        let prepared_after = PreparedDocument::open(&after_source, None)?;
        let doc_before = prepared_before.document()?;
        let doc_after = prepared_after.document()?;

        let (visual_no_artifacts, _, png_encodes) =
            diff_visual_prepared(VisualDiffPreparedInputs {
                prepared_before: &prepared_before,
                prepared_after: &prepared_after,
                doc_before,
                doc_after,
                dpi: 72,
                threshold: 0,
                emit_visual_artifacts: false,
                sink: super::VisualDiffSink::Memory,
            })?;
        assert_eq!(visual_no_artifacts.layout_changed_pages, 3);
        assert_eq!(png_encodes, 0);
        assert!(
            visual_no_artifacts
                .page_diffs
                .iter()
                .all(|page| page.diff_png.is_none()
                    && page.artifact.is_none()
                    && page.changed_pixels > 0)
        );
        assert_eq!(prepared_before.stats().ingest_count, 1);
        assert_eq!(prepared_after.stats().ingest_count, 1);
        assert_eq!(prepared_before.stats().raster_count, 3);
        assert_eq!(prepared_after.stats().raster_count, 3);
        assert_eq!(prepared_before.stats().png_encode_count, 0);
        assert_eq!(prepared_after.stats().png_encode_count, 0);

        let (visual_with_artifacts, _, artifact_png_encodes) =
            diff_visual_prepared(VisualDiffPreparedInputs {
                prepared_before: &prepared_before,
                prepared_after: &prepared_after,
                doc_before,
                doc_after,
                dpi: 72,
                threshold: 0,
                emit_visual_artifacts: true,
                sink: super::VisualDiffSink::Memory,
            })?;
        assert_eq!(artifact_png_encodes, 3);
        assert_eq!(prepared_before.stats().ingest_count, 1);
        assert_eq!(prepared_after.stats().ingest_count, 1);
        assert_eq!(prepared_before.stats().png_encode_count, 0);
        assert_eq!(prepared_after.stats().png_encode_count, 0);
        assert_eq!(
            visual_with_artifacts.layout_changed_pages,
            visual_no_artifacts.layout_changed_pages
        );
        assert_eq!(
            visual_with_artifacts.layout_regression_score,
            visual_no_artifacts.layout_regression_score
        );
        assert!(visual_with_artifacts.page_diffs.iter().all(|page| {
            page.diff_png
                .as_deref()
                .is_some_and(|bytes| bytes.starts_with(b"\x89PNG\r\n\x1a\n"))
                && page.artifact.is_some()
        }));
        let temp = tempfile::tempdir().map_err(|source| DocsightError::Io {
            path: std::path::PathBuf::from("."),
            source,
        })?;
        let streamed = super::diff_visual_to_dir(
            &before_source,
            &after_source,
            doc_before,
            doc_after,
            72,
            0,
            temp.path(),
        )?;
        assert_eq!(streamed.page_diffs.len(), 3);
        for (file_page, mem_page) in streamed
            .page_diffs
            .iter()
            .zip(&visual_with_artifacts.page_diffs)
        {
            assert!(file_page.diff_png.is_none());
            let file_artifact =
                file_page
                    .artifact
                    .as_ref()
                    .ok_or_else(|| DocsightError::MalformedDocument {
                        message: "missing streamed artifact".to_owned(),
                    })?;
            let mem_artifact =
                mem_page
                    .artifact
                    .as_ref()
                    .ok_or_else(|| DocsightError::MalformedDocument {
                        message: "missing memory artifact".to_owned(),
                    })?;
            assert_eq!(file_artifact, mem_artifact);
            let disk_path = temp.path().join(&file_artifact.relative_path);
            let disk_bytes = std::fs::read(&disk_path).map_err(|source| DocsightError::Io {
                path: disk_path,
                source,
            })?;
            assert_eq!(Some(disk_bytes.as_slice()), mem_page.diff_png.as_deref());
        }
        Ok(())
    }
}
