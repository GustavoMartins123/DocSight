use docsight_core::{
    Block, BlockContent, Diagnostic, DocsightError, Document, DocumentFormat, DocumentSource,
    FxHashMap, NoteKind, OverlayKind, PngStreamWriter, Rect, ResourceBudget, SpatialSidecarIndex,
    TableBlock, TrackedChangeKind, write_directory_atomic_with, write_file_atomic,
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

    pub fn is_zero(&self) -> bool {
        self.total() == 0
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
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
    #[serde(default, skip_serializing_if = "ChangeCounter::is_zero")]
    pub list_items: ChangeCounter,
    #[serde(default, skip_serializing_if = "ChangeCounter::is_zero")]
    pub shapes: ChangeCounter,
    #[serde(default, skip_serializing_if = "ChangeCounter::is_zero")]
    pub notes: ChangeCounter,
    #[serde(default, skip_serializing_if = "ChangeCounter::is_zero")]
    pub unknowns: ChangeCounter,
    #[serde(default, skip_serializing_if = "ChangeCounter::is_zero")]
    pub overlays: ChangeCounter,
    #[serde(default, skip_serializing_if = "ChangeCounter::is_zero")]
    pub hyperlinks: ChangeCounter,
    #[serde(default, skip_serializing_if = "ChangeCounter::is_zero")]
    pub comments: ChangeCounter,
    #[serde(default, skip_serializing_if = "ChangeCounter::is_zero")]
    pub tracked_changes: ChangeCounter,
    pub records: Vec<SemanticChangeRecord>,
    pub lineage: Vec<LineageRecord>,
    pub lineage_ambiguous: u32,
    pub evidence_limited_changes: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VisualDirtyRegion {
    pub bbox: Rect,
    pub changed_pixels: u64,
    pub before_objects: Vec<String>,
    pub after_objects: Vec<String>,
    pub suggested_crop: Rect,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirty_regions: Vec<VisualDirtyRegion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<VisualDiffArtifact>,
    #[serde(skip_serializing)]
    pub diff_png: Option<Vec<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blink_artifact: Option<VisualDiffArtifact>,
    #[serde(skip_serializing)]
    pub blink_gif: Option<Vec<u8>>,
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
    pub visual_heatmap: bool,
    pub emit_blink_gif: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            visual: false,
            dpi: 144,
            threshold: 8,
            emit_visual_artifacts: false,
            visual_heatmap: false,
            emit_blink_gif: false,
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
    if (options.visual_heatmap || options.emit_blink_gif) && !options.visual {
        return Err(DocsightError::InvalidArgument {
            message: "visual heatmap and blink gif options require visual diff to be enabled"
                .to_owned(),
        });
    }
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
    ) = if options.visual || options.emit_visual_artifacts || options.emit_blink_gif {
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
                    visual_heatmap: options.visual_heatmap,
                    emit_blink_gif: options.emit_blink_gif,
                    sink: VisualDiffSink::StagedDirectory(staging_dir),
                })?;
                let mut members = Vec::new();
                for page in &outcome.0.page_diffs {
                    if let Some(artifact) = &page.artifact {
                        members.push(artifact.relative_path.clone());
                    }
                    if let Some(blink) = &page.blink_artifact {
                        members.push(blink.relative_path.clone());
                    }
                }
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
                visual_heatmap: options.visual_heatmap,
                emit_blink_gif: options.emit_blink_gif,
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

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum TargetKind {
    Heading,
    Paragraph,
    Table,
    Figure,
    ListItem,
    Shape,
    Note,
    Unknown,
    Overlay,
    Hyperlink,
    Comment,
    TrackedChange,
}

#[derive(Clone)]
struct CachedText {
    normalized: String,
    digest: [u8; 32],
    tokens: Arc<[u128]>,
}

#[derive(Clone, Default)]
struct Neighborhood {
    previous: Option<Arc<CachedText>>,
    next: Option<Arc<CachedText>>,
    heading_path: Option<Arc<CachedText>>,
    section_index: Option<u32>,
    table_header: Option<Arc<CachedText>>,
}

struct DocumentBlockCache {
    neighborhoods: FxHashMap<docsight_core::ObjectId, Neighborhood>,
    block_text: FxHashMap<docsight_core::ObjectId, Arc<CachedText>>,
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
    key_tokens: Arc<[u128]>,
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
    rank_score: f32,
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

fn hex_prefix_16(prefix: &str, digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(prefix.len() + 32);
    output.push_str(prefix);
    for &byte in &digest[..16] {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn format_digest_label(digest: &[u8; 32]) -> String {
    hex_prefix_16("sha256:", digest)
}

fn normalize_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !output.is_empty() {
            output.push(' ');
        }
        if word.is_ascii() {
            for byte in word.bytes() {
                output.push(byte.to_ascii_lowercase() as char);
            }
        } else {
            output.push_str(&word.to_lowercase());
        }
    }
    output
}

fn token_hash128(token: &str) -> u128 {
    let digest = Sha256::digest(token.as_bytes());
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    u128::from_be_bytes(bytes)
}

fn token_hash128_cached(token: &str, cache: &mut FxHashMap<String, u128>) -> u128 {
    if let Some(&hash) = cache.get(token) {
        return hash;
    }
    let hash = token_hash128(token);
    cache.insert(token.to_owned(), hash);
    hash
}

fn sorted_token_hashes_cached(
    normalized: &str,
    cache: &mut FxHashMap<String, u128>,
) -> Arc<[u128]> {
    let mut tokens: Vec<u128> = normalized
        .split(' ')
        .filter(|token| !token.is_empty())
        .map(|token| token_hash128_cached(token, cache))
        .collect();
    tokens.sort_unstable();
    tokens.dedup();
    Arc::from(tokens)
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

fn cached_text_from_normalized(
    normalized: String,
    token_cache: &mut FxHashMap<String, u128>,
) -> CachedText {
    let digest = sha256_bytes(normalized.as_bytes());
    let tokens = sorted_token_hashes_cached(&normalized, token_cache);
    CachedText {
        normalized,
        digest,
        tokens,
    }
}

fn cached_text_with_cache(text: &str, token_cache: &mut FxHashMap<String, u128>) -> CachedText {
    cached_text_from_normalized(normalize_text(text), token_cache)
}

#[cfg(test)]
fn cached_text(text: &str) -> CachedText {
    let mut cache = FxHashMap::default();
    cached_text_with_cache(text, &mut cache)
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

const CONTEXT_DISAMBIGUATION_MIN_SCORE: f32 = 0.50;
const CONTEXT_DISAMBIGUATION_MARGIN: f32 = 0.20;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct ExactContextKey {
    heading_digest: Option<[u8; 32]>,
    section_index: Option<u32>,
    table_header_digest: Option<[u8; 32]>,
    prev_distinct_digest: Option<[u8; 32]>,
    next_distinct_digest: Option<[u8; 32]>,
}

impl ExactContextKey {
    fn has_structural_anchor(self) -> bool {
        self.heading_digest.is_some() || self.table_header_digest.is_some()
    }
}

fn is_in_contiguous_duplicate_run(item: &AlignItem) -> bool {
    item.neighborhood
        .previous
        .as_ref()
        .is_some_and(|neighbor| neighbor.digest == item.key_digest)
        || item
            .neighborhood
            .next
            .as_ref()
            .is_some_and(|neighbor| neighbor.digest == item.key_digest)
}

fn distinct_neighbor<'a>(
    neighbor: &'a Option<Arc<CachedText>>,
    self_digest: &[u8; 32],
) -> Option<&'a Arc<CachedText>> {
    let text = neighbor.as_ref()?;
    if text.tokens.is_empty() || &text.digest == self_digest {
        None
    } else {
        Some(text)
    }
}

fn exact_context_key(item: &AlignItem) -> Option<ExactContextKey> {
    let heading_digest = item.neighborhood.heading_path.as_ref().map(|t| t.digest);
    let section_index = item.neighborhood.section_index;
    let table_header_digest = item.neighborhood.table_header.as_ref().map(|t| t.digest);
    let in_contiguous_run = is_in_contiguous_duplicate_run(item);
    let prev_distinct_digest = if in_contiguous_run {
        None
    } else {
        distinct_neighbor(&item.neighborhood.previous, &item.key_digest).map(|t| t.digest)
    };
    let next_distinct_digest = if in_contiguous_run {
        None
    } else {
        distinct_neighbor(&item.neighborhood.next, &item.key_digest).map(|t| t.digest)
    };
    if heading_digest.is_none()
        && section_index.is_none()
        && table_header_digest.is_none()
        && prev_distinct_digest.is_none()
        && next_distinct_digest.is_none()
    {
        return None;
    }
    Some(ExactContextKey {
        heading_digest,
        section_index,
        table_header_digest,
        prev_distinct_digest,
        next_distinct_digest,
    })
}

fn structural_anchor_similarity(before: &AlignItem, after: &AlignItem) -> Option<f32> {
    if before.neighborhood.heading_path.is_none()
        && after.neighborhood.heading_path.is_none()
        && before.neighborhood.table_header.is_none()
        && after.neighborhood.table_header.is_none()
    {
        return None;
    }
    let mut total_weight = 0.0_f32;
    let mut weighted = 0.0_f32;
    match (
        &before.neighborhood.heading_path,
        &after.neighborhood.heading_path,
    ) {
        (Some(bh), Some(ah)) => {
            add_weight(
                &mut total_weight,
                &mut weighted,
                token_similarity(&bh.tokens, &ah.tokens),
                0.55,
            );
        }
        (Some(_), None) | (None, Some(_)) => {
            add_weight(&mut total_weight, &mut weighted, 0.0, 0.55);
        }
        (None, None) => {}
    }
    match (
        &before.neighborhood.table_header,
        &after.neighborhood.table_header,
    ) {
        (Some(bt), Some(at)) => {
            add_weight(
                &mut total_weight,
                &mut weighted,
                token_similarity(&bt.tokens, &at.tokens),
                0.35,
            );
        }
        (Some(_), None) | (None, Some(_)) => {
            add_weight(&mut total_weight, &mut weighted, 0.0, 0.35);
        }
        (None, None) => {}
    }
    match (
        before.neighborhood.section_index,
        after.neighborhood.section_index,
    ) {
        (Some(bs), Some(as_)) => {
            add_weight(
                &mut total_weight,
                &mut weighted,
                if bs == as_ { 1.0 } else { 0.0 },
                0.10,
            );
        }
        (Some(_), None) | (None, Some(_)) => {
            add_weight(&mut total_weight, &mut weighted, 0.0, 0.10);
        }
        (None, None) => {}
    }
    (total_weight > 0.0).then_some(weighted / total_weight)
}

fn alignment_rank_score(before: &AlignItem, after: &AlignItem, signals: PairSignals) -> f32 {
    let Some(anchor_score) = structural_anchor_similarity(before, after) else {
        return signals.score;
    };
    let mut total_weight = 0.0_f32;
    let mut weighted = 0.0_f32;
    if let Some(score) = signals.normalized_text {
        add_weight(&mut total_weight, &mut weighted, score, 0.45);
    }
    if let Some(score) = signals.table_shape {
        add_weight(&mut total_weight, &mut weighted, score, 0.25);
    }
    if let Some(score) = signals.image_digest {
        add_weight(&mut total_weight, &mut weighted, score, 0.40);
    }
    add_weight(&mut total_weight, &mut weighted, anchor_score, 0.30);
    if let Some(score) = signals.style {
        add_weight(&mut total_weight, &mut weighted, score, 0.06);
    }
    if let Some(score) = signals.source_path {
        add_weight(&mut total_weight, &mut weighted, score, 0.04);
    }
    if let Some(score) = signals.geometry {
        add_weight(&mut total_weight, &mut weighted, score, 0.04);
    }
    add_weight(
        &mut total_weight,
        &mut weighted,
        signals.object_confidence,
        0.05,
    );
    if total_weight <= 0.0 {
        0.0
    } else {
        weighted / total_weight
    }
}

fn structural_context_similarity(before: &AlignItem, after: &AlignItem) -> Option<f32> {
    let mut total_weight = 0.0_f32;
    let mut weighted = 0.0_f32;
    match (
        &before.neighborhood.heading_path,
        &after.neighborhood.heading_path,
    ) {
        (Some(bh), Some(ah)) => {
            add_weight(
                &mut total_weight,
                &mut weighted,
                token_similarity(&bh.tokens, &ah.tokens),
                0.45,
            );
        }
        (Some(_), None) | (None, Some(_)) => {
            add_weight(&mut total_weight, &mut weighted, 0.0, 0.45);
        }
        (None, None) => {}
    }
    match (
        before.neighborhood.section_index,
        after.neighborhood.section_index,
    ) {
        (Some(bs), Some(as_)) => {
            add_weight(
                &mut total_weight,
                &mut weighted,
                if bs == as_ { 1.0 } else { 0.0 },
                0.15,
            );
        }
        (Some(_), None) | (None, Some(_)) => {
            add_weight(&mut total_weight, &mut weighted, 0.0, 0.15);
        }
        (None, None) => {}
    }
    match (
        &before.neighborhood.table_header,
        &after.neighborhood.table_header,
    ) {
        (Some(bt), Some(at)) => {
            add_weight(
                &mut total_weight,
                &mut weighted,
                token_similarity(&bt.tokens, &at.tokens),
                0.30,
            );
        }
        (Some(_), None) | (None, Some(_)) => {
            add_weight(&mut total_weight, &mut weighted, 0.0, 0.30);
        }
        (None, None) => {}
    }
    if !is_in_contiguous_duplicate_run(before) && !is_in_contiguous_duplicate_run(after) {
        let bp = distinct_neighbor(&before.neighborhood.previous, &before.key_digest);
        let ap = distinct_neighbor(&after.neighborhood.previous, &after.key_digest);
        match (bp, ap) {
            (Some(b), Some(a)) => {
                add_weight(
                    &mut total_weight,
                    &mut weighted,
                    token_similarity(&b.tokens, &a.tokens),
                    0.15,
                );
            }
            (Some(_), None) | (None, Some(_)) => {
                add_weight(&mut total_weight, &mut weighted, 0.0, 0.15);
            }
            (None, None) => {}
        }
        let bn = distinct_neighbor(&before.neighborhood.next, &before.key_digest);
        let an = distinct_neighbor(&after.neighborhood.next, &after.key_digest);
        match (bn, an) {
            (Some(b), Some(a)) => {
                add_weight(
                    &mut total_weight,
                    &mut weighted,
                    token_similarity(&b.tokens, &a.tokens),
                    0.15,
                );
            }
            (Some(_), None) | (None, Some(_)) => {
                add_weight(&mut total_weight, &mut weighted, 0.0, 0.15);
            }
            (None, None) => {}
        }
    }
    (total_weight > 0.0).then_some(weighted / total_weight)
}

fn disambiguate_exact_group(
    before: &[AlignItem],
    after: &[AlignItem],
    before_indices: &[usize],
    after_indices: &[usize],
) -> (Vec<CandidatePair>, Vec<usize>, Vec<usize>) {
    let any_context = before_indices
        .iter()
        .any(|&bi| exact_context_key(&before[bi]).is_some())
        || after_indices
            .iter()
            .any(|&ai| exact_context_key(&after[ai]).is_some());
    if !any_context {
        return (Vec::new(), before_indices.to_vec(), after_indices.to_vec());
    }

    let mut before_by_ctx: FxHashMap<ExactContextKey, Vec<usize>> = FxHashMap::default();
    let mut after_by_ctx: FxHashMap<ExactContextKey, Vec<usize>> = FxHashMap::default();
    for &bi in before_indices {
        if let Some(key) = exact_context_key(&before[bi]) {
            before_by_ctx.entry(key).or_default().push(bi);
        }
    }
    for &ai in after_indices {
        if let Some(key) = exact_context_key(&after[ai]) {
            after_by_ctx.entry(key).or_default().push(ai);
        }
    }

    let mut matched = Vec::new();
    let mut used_before: BTreeSet<usize> = BTreeSet::new();
    let mut used_after: BTreeSet<usize> = BTreeSet::new();

    let mut seen_keys: FxHashMap<ExactContextKey, ()> = FxHashMap::default();
    for &bi in before_indices {
        let Some(key) = exact_context_key(&before[bi]) else {
            continue;
        };
        if seen_keys.insert(key, ()).is_some() {
            continue;
        }
        let Some(b_list) = before_by_ctx.get(&key) else {
            continue;
        };
        let Some(a_list) = after_by_ctx.get(&key) else {
            continue;
        };
        if b_list.len() == 1 && a_list.len() == 1 {
            let ai = a_list[0];
            if let Some(pair) =
                candidate_pair(bi, ai, &before[bi], &after[ai]).filter(|candidate| candidate.exact)
            {
                used_before.insert(bi);
                used_after.insert(ai);
                matched.push(pair);
            }
        } else if key.has_structural_anchor() && b_list.len() == a_list.len() {
            let group: Option<Vec<CandidatePair>> = b_list
                .iter()
                .zip(a_list)
                .map(|(&group_bi, &group_ai)| {
                    candidate_pair(group_bi, group_ai, &before[group_bi], &after[group_ai])
                        .filter(|candidate| candidate.exact)
                })
                .collect();
            if let Some(group) = group {
                for &group_bi in b_list {
                    used_before.insert(group_bi);
                }
                for &group_ai in a_list {
                    used_after.insert(group_ai);
                }
                matched.extend(group);
            }
        }
    }

    let mut rem_before: Vec<usize> = before_indices
        .iter()
        .copied()
        .filter(|bi| !used_before.contains(bi))
        .collect();
    let mut rem_after: Vec<usize> = after_indices
        .iter()
        .copied()
        .filter(|ai| !used_after.contains(ai))
        .collect();

    if !rem_before.is_empty() && !rem_after.is_empty() {
        let mut best_for_before: Vec<(Option<usize>, f32, f32)> =
            vec![(None, -1.0, -1.0); rem_before.len()];
        let mut best_for_after: Vec<(Option<usize>, f32, f32)> =
            vec![(None, -1.0, -1.0); rem_after.len()];
        for (b_pos, &bi) in rem_before.iter().enumerate() {
            for (a_pos, &ai) in rem_after.iter().enumerate() {
                let score = structural_context_similarity(&before[bi], &after[ai]).unwrap_or(-1.0);
                if score < 0.0 {
                    continue;
                }
                let b_entry = &mut best_for_before[b_pos];
                if score > b_entry.1 {
                    b_entry.2 = b_entry.1;
                    b_entry.1 = score;
                    b_entry.0 = Some(a_pos);
                } else if score > b_entry.2 {
                    b_entry.2 = score;
                }
                let a_entry = &mut best_for_after[a_pos];
                if score > a_entry.1 {
                    a_entry.2 = a_entry.1;
                    a_entry.1 = score;
                    a_entry.0 = Some(b_pos);
                } else if score > a_entry.2 {
                    a_entry.2 = score;
                }
            }
        }
        for (b_pos, &bi) in rem_before.iter().enumerate() {
            let (Some(a_pos), b_best, b_second) = best_for_before[b_pos] else {
                continue;
            };
            let (Some(back_b_pos), a_best, a_second) = best_for_after[a_pos] else {
                continue;
            };
            if back_b_pos != b_pos {
                continue;
            }
            let b_margin = if b_second < 0.0 {
                b_best
            } else {
                b_best - b_second
            };
            let a_margin = if a_second < 0.0 {
                a_best
            } else {
                a_best - a_second
            };
            if b_best >= CONTEXT_DISAMBIGUATION_MIN_SCORE
                && b_margin > CONTEXT_DISAMBIGUATION_MARGIN
                && a_margin > CONTEXT_DISAMBIGUATION_MARGIN
            {
                let ai = rem_after[a_pos];
                if let Some(pair) = candidate_pair(bi, ai, &before[bi], &after[ai])
                    .filter(|candidate| candidate.exact)
                {
                    used_before.insert(bi);
                    used_after.insert(ai);
                    matched.push(pair);
                }
            }
        }
        rem_before.retain(|bi| !used_before.contains(bi));
        rem_after.retain(|ai| !used_after.contains(ai));
    }

    (matched, rem_before, rem_after)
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
        if before_indices.len() == 1 && after_indices.len() == 1 {
            let bi = before_indices[0];
            let ai = after_indices[0];
            if let Some(pair) =
                candidate_pair(bi, ai, &before[bi], &after[ai]).filter(|candidate| candidate.exact)
            {
                handled_before[bi] = true;
                handled_after[ai] = true;
                pairs.push(pair);
            }
            continue;
        }
        if before_indices.is_empty() || after_indices.is_empty() {
            continue;
        }
        let equal_original_counts = before_indices.len() == after_indices.len();
        let (resolved, rem_before, rem_after) =
            disambiguate_exact_group(before, after, &before_indices, after_indices);
        for pair in resolved {
            handled_before[pair.before_index] = true;
            handled_after[pair.after_index] = true;
            pairs.push(pair);
        }
        if rem_before.is_empty() || rem_after.is_empty() {
            continue;
        }
        if equal_original_counts && rem_before.len() == rem_after.len() {
            let group: Option<Vec<CandidatePair>> = rem_before
                .iter()
                .zip(&rem_after)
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
                for &b in &rem_before {
                    handled_before[b] = true;
                }
                for &a in &rem_after {
                    handled_after[a] = true;
                }
                pairs.extend(group);
            }
        } else {
            for &b in &rem_before {
                handled_before[b] = true;
            }
            for &a in &rem_after {
                handled_after[a] = true;
            }
            exact_groups.push(AlignmentAmbiguity::ExactGroup {
                before_indices: rem_before,
                after_indices: rem_after,
            });
        }
    }
    (pairs, exact_groups, handled_before, handled_after)
}

fn content_groups(items: &[AlignItem]) -> FxHashMap<(TargetKind, [u8; 32]), Vec<usize>> {
    let mut groups: FxHashMap<(TargetKind, [u8; 32]), Vec<usize>> =
        FxHashMap::with_capacity_and_hasher(items.len(), Default::default());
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

#[derive(Clone, Copy, Default)]
struct CandidateHit {
    exact_digest: bool,
    hits: usize,
}

struct CandidateHitTable {
    stamps: Vec<u32>,
    hits: Vec<CandidateHit>,
    touched: Vec<usize>,
    generation: u32,
}

impl CandidateHitTable {
    fn new(len: usize) -> Self {
        Self {
            stamps: vec![0; len],
            hits: vec![CandidateHit::default(); len],
            touched: Vec::new(),
            generation: 0,
        }
    }

    fn clear(&mut self) {
        self.touched.clear();
        if self.generation == u32::MAX {
            self.stamps.fill(0);
            self.generation = 1;
        } else {
            self.generation += 1;
        }
    }

    fn record_hit(&mut self, after_index: usize, weight: usize) {
        if self.stamps[after_index] != self.generation {
            self.stamps[after_index] = self.generation;
            self.hits[after_index] = CandidateHit {
                exact_digest: false,
                hits: weight,
            };
            self.touched.push(after_index);
        } else {
            self.hits[after_index].hits = self.hits[after_index].hits.saturating_add(weight);
        }
    }

    fn len(&self) -> usize {
        self.touched.len()
    }
}

fn collect_window(postings: &[usize], anchor: usize, radius: usize, out: &mut CandidateHitTable) {
    let center = postings.partition_point(|&value| value < anchor);
    let start = center.saturating_sub(radius);
    let end = center.saturating_add(radius).min(postings.len());
    for &after_index in &postings[start..end] {
        out.record_hit(after_index, 1);
    }
}

fn collect_structural_postings(
    postings: &[usize],
    anchor: usize,
    max_posting_len: Option<usize>,
    out: &mut CandidateHitTable,
) -> usize {
    let Some(limit) = max_posting_len else {
        for &after_index in postings {
            out.record_hit(after_index, 1);
        }
        return 0;
    };
    if postings.len() <= limit {
        for &after_index in postings {
            out.record_hit(after_index, 1);
        }
        0
    } else {
        let half = limit / 2;
        let center = postings.partition_point(|&value| value < anchor);
        let max_start = postings.len() - limit;
        let start = center.saturating_sub(half).min(max_start);
        for &after_index in &postings[start..start + limit] {
            out.record_hit(after_index, 1);
        }
        postings.len() - limit
    }
}

fn generate_candidates<'a>(
    before: &'a [AlignItem],
    after: &'a [AlignItem],
    handled_before: &[bool],
    handled_after: &[bool],
    target_type: &str,
    pruning: Option<CandidatePruningLimits>,
) -> (Vec<CandidatePair>, Vec<Diagnostic>) {
    let mut after_tokens: FxHashMap<u128, Vec<usize>> = FxHashMap::default();
    let mut after_table_shape: FxHashMap<(u32, u32), Vec<usize>> = FxHashMap::default();
    let mut after_table_rows: FxHashMap<u32, Vec<usize>> = FxHashMap::default();
    let mut after_table_cols: FxHashMap<u32, Vec<usize>> = FxHashMap::default();
    let mut after_source_path: FxHashMap<&'a str, Vec<usize>> = FxHashMap::default();
    let mut after_image_digest: FxHashMap<&'a str, Vec<usize>> = FxHashMap::default();

    for (after_index, item) in after.iter().enumerate() {
        if handled_after[after_index] {
            continue;
        }
        for &token in item.key_tokens.iter() {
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

    let mut after_shingles: Option<FxHashMap<[u8; 16], Vec<usize>>> = None;
    let mut prune = PruneTracker::default();
    let mut candidates = Vec::new();
    let mut per_item = CandidateHitTable::new(after.len());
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
        for &token in before_item.key_tokens.iter() {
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
                    per_item.record_hit(after_index, 1);
                }
            }
        }

        if hit_dense_token && let Some(limits) = pruning {
            let shingle_index = after_shingles.get_or_insert_with(|| {
                let mut map: FxHashMap<[u8; 16], Vec<usize>> = FxHashMap::default();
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
                        per_item.record_hit(after_index, 2);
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

        if let Some(limits) = pruning
            && per_item.len() > limits.max_candidates_per_item
        {
            let mut ranked: Vec<(bool, Reverse<usize>, &str, usize)> = per_item
                .touched
                .iter()
                .map(|&after_index| {
                    let hit = per_item.hits[after_index];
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
            for (_, _, _, after_index) in ranked.into_iter().take(limits.max_candidates_per_item) {
                if let Some(candidate) =
                    candidate_pair(before_index, after_index, before_item, &after[after_index])
                {
                    candidates.push(candidate);
                }
            }
        } else {
            per_item.touched.sort_unstable();
            for &after_index in &per_item.touched {
                if let Some(candidate) =
                    candidate_pair(before_index, after_index, before_item, &after[after_index])
                {
                    candidates.push(candidate);
                }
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
            .rank_score
            .total_cmp(&left.rank_score)
            .then_with(|| right.signals.score.total_cmp(&left.signals.score))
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
    let best_score = candidates[first_index].rank_score;
    if best_score - candidates[second_index].rank_score > AMBIGUITY_MARGIN {
        return None;
    }
    let contenders: Vec<CandidatePair> = adj
        .iter()
        .map(|&pair_index| candidates[pair_index])
        .take_while(|candidate| best_score - candidate.rank_score <= AMBIGUITY_MARGIN)
        .collect();
    (contenders.len() > 1).then_some(contenders)
}

fn add_weight(total: &mut f32, weighted: &mut f32, score: f32, weight: f32) {
    *total += weight;
    *weighted += score * weight;
}

fn neighborhood_score(before: &Neighborhood, after: &Neighborhood) -> Option<f32> {
    let mut total = 0.0_f32;
    let mut weight = 0.0_f32;
    if let (Some(before_previous), Some(after_previous)) = (&before.previous, &after.previous) {
        total += token_similarity(&before_previous.tokens, &after_previous.tokens);
        weight += 1.0;
    }
    if let (Some(before_next), Some(after_next)) = (&before.next, &after.next) {
        total += token_similarity(&before_next.tokens, &after_next.tokens);
        weight += 1.0;
    }
    match (&before.heading_path, &after.heading_path) {
        (Some(bh), Some(ah)) => {
            total += token_similarity(&bh.tokens, &ah.tokens) * 3.0;
            weight += 3.0;
        }
        (Some(_), None) | (None, Some(_)) => {
            weight += 3.0;
        }
        (None, None) => {}
    }
    if let (Some(bs), Some(as_)) = (before.section_index, after.section_index) {
        total += if bs == as_ { 1.0 } else { 0.0 };
        weight += 1.0;
    }
    match (&before.table_header, &after.table_header) {
        (Some(bt), Some(at)) => {
            total += token_similarity(&bt.tokens, &at.tokens) * 2.0;
            weight += 2.0;
        }
        (Some(_), None) | (None, Some(_)) => {
            weight += 2.0;
        }
        (None, None) => {}
    }
    (weight > 0.0).then_some(total / weight)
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
    let rank_score = alignment_rank_score(before, after, signals);
    let threshold =
        if signals.exact || before.table_shape.is_some() || before.image_digest.is_some() {
            STRUCTURAL_SIMILARITY_THRESHOLD
        } else {
            TEXT_SIMILARITY_THRESHOLD
        };
    if signals.score.max(rank_score) < threshold {
        return None;
    }
    Some(CandidatePair {
        before_index,
        after_index,
        exact: signals.exact,
        signals,
        rank_score,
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
    hex_prefix_16("lin_", &digest)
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
    hex_prefix_16("lin_", &digest)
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
                id: hex_prefix_16("lin_", &digest),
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
    let mut token_cache: FxHashMap<String, u128> = FxHashMap::default();
    let before_cache = document_block_cache(before, &mut token_cache);
    let after_cache = document_block_cache(after, &mut token_cache);

    let heading_items = |document: &Document,
                         doc_sha: &Arc<str>,
                         block_cache: &DocumentBlockCache,
                         token_cache: &mut FxHashMap<String, u128>|
     -> Vec<AlignItem> {
        document
            .headings()
            .map(|(block, heading)| {
                let key = normalize_text(&format!("h{}:{}", heading.level, heading.text));
                align_item(
                    TargetKind::Heading,
                    doc_sha,
                    block_cache,
                    block,
                    key,
                    None,
                    None,
                    heading.text.clone(),
                    AlignMetadata {
                        style_id: heading.style_id.clone(),
                        table_shape: None,
                        table_index: None,
                        image_digest: None,
                    },
                    token_cache,
                )
            })
            .collect()
    };
    let headings = {
        let b = heading_items(before, &before_sha, &before_cache, &mut token_cache);
        let a = heading_items(after, &after_sha, &after_cache, &mut token_cache);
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
                           block_cache: &DocumentBlockCache,
                           token_cache: &mut FxHashMap<String, u128>|
     -> Vec<AlignItem> {
        document
            .paragraphs()
            .map(|(block, paragraph)| {
                let cached = block_cache.block_text.get(&block.id);
                let key = cached
                    .map(|c| c.normalized.clone())
                    .unwrap_or_else(|| normalize_text(&paragraph.text));
                align_item(
                    TargetKind::Paragraph,
                    doc_sha,
                    block_cache,
                    block,
                    key,
                    cached,
                    None,
                    paragraph.text.clone(),
                    AlignMetadata {
                        style_id: paragraph.style_id.clone(),
                        table_shape: None,
                        table_index: None,
                        image_digest: None,
                    },
                    token_cache,
                )
            })
            .collect()
    };
    let paragraphs = {
        let b = paragraph_items(before, &before_sha, &before_cache, &mut token_cache);
        let a = paragraph_items(after, &after_sha, &after_cache, &mut token_cache);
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
                           block_cache: &DocumentBlockCache,
                           token_cache: &mut FxHashMap<String, u128>|
         -> Vec<AlignItem> {
            document
                .tables()
                .enumerate()
                .map(|(table_index, (block, table))| {
                    let canonical_digest = canonical_table_digest(table);
                    let cached = block_cache.block_text.get(&block.id);
                    let token_text = cached
                        .map(|c| c.normalized.clone())
                        .unwrap_or_else(|| canonical_table_token_text(table));
                    align_item(
                        TargetKind::Table,
                        doc_sha,
                        block_cache,
                        block,
                        token_text,
                        cached,
                        Some(canonical_digest),
                        format!("{}x{}", table.rows, table.columns),
                        AlignMetadata {
                            style_id: None,
                            table_shape: Some((table.rows, table.columns)),
                            table_index: Some(table_index),
                            image_digest: None,
                        },
                        token_cache,
                    )
                })
                .collect()
        };
        let b = table_items(before, &before_sha, &before_cache, &mut token_cache);
        let a = table_items(after, &after_sha, &after_cache, &mut token_cache);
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
                        block_cache: &DocumentBlockCache,
                        token_cache: &mut FxHashMap<String, u128>|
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
                    block_cache,
                    block,
                    key,
                    None,
                    None,
                    display,
                    AlignMetadata {
                        style_id: None,
                        table_shape: None,
                        table_index: None,
                        image_digest: digest.map(str::to_owned),
                    },
                    token_cache,
                )
            })
            .collect()
    };
    let images = {
        let b = figure_items(before, &before_sha, &before_cache, &mut token_cache);
        let a = figure_items(after, &after_sha, &after_cache, &mut token_cache);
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

    let list_items = {
        let b = list_item_align_items(before, &before_sha, &before_cache, &mut token_cache);
        let a = list_item_align_items(after, &after_sha, &after_cache, &mut token_cache);
        diff_collection(
            &b,
            &a,
            &DiffContext {
                target_type: "list_item",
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

    let shapes = {
        let b = shape_align_items(before, &before_sha, &before_cache, &mut token_cache);
        let a = shape_align_items(after, &after_sha, &after_cache, &mut token_cache);
        diff_collection(
            &b,
            &a,
            &DiffContext {
                target_type: "shape",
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

    let notes = {
        let b = note_align_items(before, &before_sha, &before_cache, &mut token_cache);
        let a = note_align_items(after, &after_sha, &after_cache, &mut token_cache);
        diff_collection(
            &b,
            &a,
            &DiffContext {
                target_type: "note",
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

    let unknowns = {
        let b = unknown_align_items(before, &before_sha, &before_cache, &mut token_cache);
        let a = unknown_align_items(after, &after_sha, &after_cache, &mut token_cache);
        diff_collection(
            &b,
            &a,
            &DiffContext {
                target_type: "unknown",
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

    let overlays = {
        let b = overlay_align_items(before, &before_sha, &mut token_cache);
        let a = overlay_align_items(after, &after_sha, &mut token_cache);
        diff_collection(
            &b,
            &a,
            &DiffContext {
                target_type: "overlay",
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

    let hyperlinks = {
        let b = hyperlink_align_items(before, &before_sha, &mut token_cache);
        let a = hyperlink_align_items(after, &after_sha, &mut token_cache);
        diff_collection(
            &b,
            &a,
            &DiffContext {
                target_type: "hyperlink",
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

    let comments = {
        let b = comment_align_items(before, &before_sha, &mut token_cache);
        let a = comment_align_items(after, &after_sha, &mut token_cache);
        diff_collection(
            &b,
            &a,
            &DiffContext {
                target_type: "comment",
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

    let tracked_changes = {
        let b = tracked_change_align_items(before, &before_sha, &mut token_cache);
        let a = tracked_change_align_items(after, &after_sha, &mut token_cache);
        diff_collection(
            &b,
            &a,
            &DiffContext {
                target_type: "tracked_change",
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
        .saturating_add(images.total())
        .saturating_add(list_items.total())
        .saturating_add(shapes.total())
        .saturating_add(notes.total())
        .saturating_add(unknowns.total())
        .saturating_add(overlays.total())
        .saturating_add(hyperlinks.total())
        .saturating_add(comments.total())
        .saturating_add(tracked_changes.total());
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
            list_items,
            shapes,
            notes,
            unknowns,
            overlays,
            hyperlinks,
            comments,
            tracked_changes,
            records,
            lineage,
            lineage_ambiguous,
            evidence_limited_changes,
        },
        warnings,
    })
}

fn sha256_fields(tag: &[u8], fields: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(tag);
    hasher.update([0]);
    for field in fields {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field);
    }
    hasher.finalize().into()
}

fn note_kind_label(kind: NoteKind) -> &'static str {
    match kind {
        NoteKind::Footnote => "footnote",
        NoteKind::Endnote => "endnote",
    }
}

fn overlay_kind_label(kind: OverlayKind) -> &'static str {
    match kind {
        OverlayKind::Header => "header",
        OverlayKind::Footer => "footer",
        OverlayKind::Watermark => "watermark",
        OverlayKind::CommentMarker => "comment_marker",
        OverlayKind::Annotation => "annotation",
    }
}

fn tracked_change_kind_label(kind: TrackedChangeKind) -> &'static str {
    match kind {
        TrackedChangeKind::Insert => "insert",
        TrackedChangeKind::Delete => "delete",
        TrackedChangeKind::MoveFrom => "move_from",
        TrackedChangeKind::MoveTo => "move_to",
    }
}

fn quantize_coord(value: f32) -> [u8; 8] {
    ((f64::from(value) * 100.0).round() as i64).to_be_bytes()
}

fn list_item_align_items(
    document: &Document,
    doc_sha: &Arc<str>,
    block_cache: &DocumentBlockCache,
    token_cache: &mut FxHashMap<String, u128>,
) -> Vec<AlignItem> {
    document
        .list_items()
        .map(|(block, item)| {
            let cached = block_cache.block_text.get(&block.id);
            let normalized_text = cached
                .map(|c| c.normalized.clone())
                .unwrap_or_else(|| normalize_text(&item.text));
            let marker = item.marker.as_deref().unwrap_or("");
            let ordered = match item.ordered {
                Some(true) => "true",
                Some(false) => "false",
                None => "",
            };
            let format = item.format.as_deref().unwrap_or("");
            let pattern = item.pattern.as_deref().unwrap_or("");
            let (key, reused_cache) = if normalized_text.is_empty() {
                (normalize_text(marker), None)
            } else {
                (normalized_text.clone(), cached)
            };
            let level_bytes = [item.level];
            let digest = sha256_fields(
                b"list_item",
                &[
                    &level_bytes,
                    marker.as_bytes(),
                    ordered.as_bytes(),
                    format.as_bytes(),
                    pattern.as_bytes(),
                    normalized_text.as_bytes(),
                ],
            );
            let display = if marker.is_empty() {
                format!("[level {}] {}", item.level, item.text)
            } else {
                format!("[level {}] {marker} {}", item.level, item.text)
            };
            align_item(
                TargetKind::ListItem,
                doc_sha,
                block_cache,
                block,
                key,
                reused_cache,
                Some(digest),
                display,
                AlignMetadata {
                    style_id: item.style_id.clone(),
                    table_shape: None,
                    table_index: None,
                    image_digest: None,
                },
                token_cache,
            )
        })
        .collect()
}

fn shape_align_items(
    document: &Document,
    doc_sha: &Arc<str>,
    block_cache: &DocumentBlockCache,
    token_cache: &mut FxHashMap<String, u128>,
) -> Vec<AlignItem> {
    document
        .blocks
        .iter()
        .filter_map(|block| match &block.content {
            BlockContent::Shape(shape) => Some((block, shape)),
            _ => None,
        })
        .map(|(block, shape)| {
            let raw_label = shape.label.as_deref().unwrap_or("");
            let cached = block_cache.block_text.get(&block.id);
            let normalized_label = cached
                .map(|c| c.normalized.clone())
                .unwrap_or_else(|| normalize_text(raw_label));
            let (key, reused_cache) = if normalized_label.is_empty() {
                (normalize_text(&shape.shape_type), None)
            } else {
                (normalized_label.clone(), cached)
            };
            let page_bytes = block.page.unwrap_or(0).to_be_bytes();
            let bbox_bytes = block.bbox.map_or([0_u8; 32], |rect| {
                let mut buf = [0_u8; 32];
                buf[0..8].copy_from_slice(&quantize_coord(rect.x0));
                buf[8..16].copy_from_slice(&quantize_coord(rect.y0));
                buf[16..24].copy_from_slice(&quantize_coord(rect.x1));
                buf[24..32].copy_from_slice(&quantize_coord(rect.y1));
                buf
            });
            let digest = sha256_fields(
                b"shape",
                &[
                    shape.shape_type.as_bytes(),
                    normalized_label.as_bytes(),
                    &page_bytes,
                    &bbox_bytes,
                ],
            );
            let geom = block
                .bbox
                .map(|rect| format!(" @ {}", geometry_label(block.page, rect)))
                .unwrap_or_default();
            let display = if raw_label.is_empty() {
                format!("{}{geom}", shape.shape_type)
            } else {
                format!("{} \"{raw_label}\"{geom}", shape.shape_type)
            };
            align_item(
                TargetKind::Shape,
                doc_sha,
                block_cache,
                block,
                key,
                reused_cache,
                Some(digest),
                display,
                AlignMetadata {
                    style_id: None,
                    table_shape: None,
                    table_index: None,
                    image_digest: None,
                },
                token_cache,
            )
        })
        .collect()
}

fn note_align_items(
    document: &Document,
    doc_sha: &Arc<str>,
    block_cache: &DocumentBlockCache,
    token_cache: &mut FxHashMap<String, u128>,
) -> Vec<AlignItem> {
    document
        .notes()
        .map(|(block, note)| {
            let kind = note_kind_label(note.kind);
            let cached = block_cache.block_text.get(&block.id);
            let normalized_text = cached
                .map(|c| c.normalized.clone())
                .unwrap_or_else(|| normalize_text(&note.text));
            let digest = sha256_fields(
                b"note",
                &[
                    kind.as_bytes(),
                    note.note_id.as_bytes(),
                    normalized_text.as_bytes(),
                ],
            );
            let display = format!("{kind} [{}] {}", note.note_id, note.text);
            align_item(
                TargetKind::Note,
                doc_sha,
                block_cache,
                block,
                normalized_text,
                cached,
                Some(digest),
                display,
                AlignMetadata {
                    style_id: None,
                    table_shape: None,
                    table_index: None,
                    image_digest: None,
                },
                token_cache,
            )
        })
        .collect()
}

fn unknown_align_items(
    document: &Document,
    doc_sha: &Arc<str>,
    block_cache: &DocumentBlockCache,
    token_cache: &mut FxHashMap<String, u128>,
) -> Vec<AlignItem> {
    document
        .blocks
        .iter()
        .filter_map(|block| match &block.content {
            BlockContent::Unknown(unknown) => Some((block, unknown)),
            _ => None,
        })
        .map(|(block, unknown)| {
            let details = unknown.details.as_deref().unwrap_or("");
            let cached = block_cache.block_text.get(&block.id);
            let normalized_details = cached
                .map(|c| c.normalized.clone())
                .unwrap_or_else(|| normalize_text(details));
            let (key, reused_cache) = if normalized_details.is_empty() {
                (normalize_text(&unknown.raw_tag), None)
            } else {
                (normalized_details, cached)
            };
            let digest = sha256_fields(
                b"unknown",
                &[
                    unknown.raw_tag.as_bytes(),
                    details.as_bytes(),
                    block.source.path.as_bytes(),
                ],
            );
            let display = if details.is_empty() {
                format!("{} ({})", unknown.raw_tag, block.source.path)
            } else {
                format!("{} ({}): {details}", unknown.raw_tag, block.source.path)
            };
            align_item(
                TargetKind::Unknown,
                doc_sha,
                block_cache,
                block,
                key,
                reused_cache,
                Some(digest),
                display,
                AlignMetadata {
                    style_id: None,
                    table_shape: None,
                    table_index: None,
                    image_digest: None,
                },
                token_cache,
            )
        })
        .collect()
}

fn overlay_align_items(
    document: &Document,
    doc_sha: &Arc<str>,
    token_cache: &mut FxHashMap<String, u128>,
) -> Vec<AlignItem> {
    let mut items = Vec::new();
    for page in &document.pages {
        for overlay in &page.overlays {
            let kind = overlay_kind_label(overlay.kind);
            let normalized_text = normalize_text(&overlay.text);
            let subtype = overlay.subtype.as_deref().unwrap_or("");
            let author = overlay.author.as_deref().unwrap_or("");
            let subject = overlay.subject.as_deref().unwrap_or("");
            let key = if normalized_text.is_empty() {
                normalize_text(if subtype.is_empty() { kind } else { subtype })
            } else {
                normalized_text.clone()
            };
            let page_bytes = overlay.page.to_be_bytes();
            let digest = sha256_fields(
                b"overlay",
                &[
                    kind.as_bytes(),
                    &page_bytes,
                    normalized_text.as_bytes(),
                    subtype.as_bytes(),
                    author.as_bytes(),
                    subject.as_bytes(),
                ],
            );
            let mut meta_parts = Vec::new();
            if !subtype.is_empty() {
                meta_parts.push(subtype.to_owned());
            }
            if !author.is_empty() {
                meta_parts.push(format!("by {author}"));
            }
            let meta = if meta_parts.is_empty() {
                String::new()
            } else {
                format!(" ({})", meta_parts.join(" "))
            };
            let display = if overlay.text.is_empty() {
                format!("{kind} [p.{}]{meta}", overlay.page)
            } else {
                format!("{kind} [p.{}]{meta} {}", overlay.page, overlay.text)
            };
            items.push(align_raw_item(
                AlignRawItemArgs {
                    target_kind: TargetKind::Overlay,
                    document_sha256: doc_sha,
                    object_id: overlay.id.to_string(),
                    page: Some(overlay.page),
                    bbox: overlay.bbox,
                    source_path: overlay.source.path.clone(),
                    confidence: 1.0,
                    neighborhood: Neighborhood::default(),
                    normalized_key: key,
                    cached_text: None,
                    explicit_digest: Some(digest),
                    display,
                    metadata: AlignMetadata {
                        style_id: None,
                        table_shape: None,
                        table_index: None,
                        image_digest: None,
                    },
                },
                token_cache,
            ));
        }
    }
    items
}

fn hyperlink_align_items(
    document: &Document,
    doc_sha: &Arc<str>,
    token_cache: &mut FxHashMap<String, u128>,
) -> Vec<AlignItem> {
    document
        .links
        .iter()
        .map(|link| {
            let normalized_text = normalize_text(&link.text);
            let anchor = link.anchor_path.as_deref().unwrap_or("");
            let external = if link.is_external { "true" } else { "false" };
            let key = normalize_text(&format!("{} {}", link.text, link.target));
            let digest = sha256_fields(
                b"hyperlink",
                &[
                    link.target.as_bytes(),
                    normalized_text.as_bytes(),
                    external.as_bytes(),
                    anchor.as_bytes(),
                ],
            );
            let display = if anchor.is_empty() {
                format!("{} -> {}", link.text, link.target)
            } else {
                format!("{} -> {} (anchor: {anchor})", link.text, link.target)
            };
            align_raw_item(
                AlignRawItemArgs {
                    target_kind: TargetKind::Hyperlink,
                    document_sha256: doc_sha,
                    object_id: link.id.to_string(),
                    page: link.page,
                    bbox: link.bbox,
                    source_path: link.source.path.clone(),
                    confidence: 1.0,
                    neighborhood: Neighborhood::default(),
                    normalized_key: key,
                    cached_text: None,
                    explicit_digest: Some(digest),
                    display,
                    metadata: AlignMetadata {
                        style_id: None,
                        table_shape: None,
                        table_index: None,
                        image_digest: None,
                    },
                },
                token_cache,
            )
        })
        .collect()
}

fn comment_align_items(
    document: &Document,
    doc_sha: &Arc<str>,
    token_cache: &mut FxHashMap<String, u128>,
) -> Vec<AlignItem> {
    document
        .comments
        .iter()
        .map(|comment| {
            let normalized_text = normalize_text(&comment.text);
            let author = comment.author.as_deref().unwrap_or("");
            let date = comment.date.as_deref().unwrap_or("");
            let anchor = comment.anchor_path.as_deref().unwrap_or("");
            let digest = sha256_fields(
                b"comment",
                &[
                    author.as_bytes(),
                    date.as_bytes(),
                    normalized_text.as_bytes(),
                    anchor.as_bytes(),
                ],
            );
            let mut meta_parts = Vec::new();
            if !author.is_empty() {
                meta_parts.push(author.to_owned());
            }
            if !date.is_empty() {
                meta_parts.push(format!("@ {date}"));
            }
            if !anchor.is_empty() {
                meta_parts.push(format!("anchor={anchor}"));
            }
            let display = if meta_parts.is_empty() {
                comment.text.clone()
            } else {
                format!("[{}] {}", meta_parts.join(" "), comment.text)
            };
            align_raw_item(
                AlignRawItemArgs {
                    target_kind: TargetKind::Comment,
                    document_sha256: doc_sha,
                    object_id: comment.id.to_string(),
                    page: comment.page,
                    bbox: None,
                    source_path: comment.source.path.clone(),
                    confidence: 1.0,
                    neighborhood: Neighborhood::default(),
                    normalized_key: normalized_text,
                    cached_text: None,
                    explicit_digest: Some(digest),
                    display,
                    metadata: AlignMetadata {
                        style_id: None,
                        table_shape: None,
                        table_index: None,
                        image_digest: None,
                    },
                },
                token_cache,
            )
        })
        .collect()
}

fn tracked_change_align_items(
    document: &Document,
    doc_sha: &Arc<str>,
    token_cache: &mut FxHashMap<String, u128>,
) -> Vec<AlignItem> {
    document
        .tracked_changes
        .records
        .iter()
        .map(|record| {
            let kind = tracked_change_kind_label(record.kind);
            let normalized_text = normalize_text(&record.text);
            let author = record.author.as_deref().unwrap_or("");
            let date = record.date.as_deref().unwrap_or("");
            let linked_block = record
                .block_id
                .as_ref()
                .and_then(|id| document.find_block(id.as_str()));
            let page = linked_block.and_then(|block| block.page);
            let bbox = linked_block.and_then(|block| block.bbox);
            let source_path = linked_block.map_or_else(
                || format!("tracked_change/{kind}/{}", record.id),
                |block| block.source.path.clone(),
            );
            let digest = sha256_fields(
                b"tracked_change",
                &[
                    kind.as_bytes(),
                    record.id.as_bytes(),
                    author.as_bytes(),
                    date.as_bytes(),
                    normalized_text.as_bytes(),
                ],
            );
            let mut meta_parts = vec![format!("id={}", record.id)];
            if !author.is_empty() {
                meta_parts.push(format!("author={author}"));
            }
            if !date.is_empty() {
                meta_parts.push(format!("date={date}"));
            }
            let display = if record.kind == TrackedChangeKind::Delete {
                format!(
                    "{kind} [{}] deleted=\"{}\"",
                    meta_parts.join(" "),
                    record.text
                )
            } else {
                format!("{kind} [{}] {}", meta_parts.join(" "), record.text)
            };
            align_raw_item(
                AlignRawItemArgs {
                    target_kind: TargetKind::TrackedChange,
                    document_sha256: doc_sha,
                    object_id: record.id.clone(),
                    page,
                    bbox,
                    source_path,
                    confidence: 1.0,
                    neighborhood: Neighborhood::default(),
                    normalized_key: normalized_text,
                    cached_text: None,
                    explicit_digest: Some(digest),
                    display,
                    metadata: AlignMetadata {
                        style_id: None,
                        table_shape: None,
                        table_index: None,
                        image_digest: None,
                    },
                },
                token_cache,
            )
        })
        .collect()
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
        TargetKind::ListItem => b"list_item",
        TargetKind::Shape => b"shape",
        TargetKind::Note => b"note",
        TargetKind::Unknown => b"unknown",
        TargetKind::Overlay => b"overlay",
        TargetKind::Hyperlink => b"hyperlink",
        TargetKind::Comment => b"comment",
        TargetKind::TrackedChange => b"tracked_change",
    }
}

struct AlignRawItemArgs<'a> {
    target_kind: TargetKind,
    document_sha256: &'a Arc<str>,
    object_id: String,
    page: Option<u32>,
    bbox: Option<Rect>,
    source_path: String,
    confidence: f32,
    neighborhood: Neighborhood,
    normalized_key: String,
    cached_text: Option<&'a Arc<CachedText>>,
    explicit_digest: Option<[u8; 32]>,
    display: String,
    metadata: AlignMetadata,
}

fn align_raw_item(
    args: AlignRawItemArgs<'_>,
    token_cache: &mut FxHashMap<String, u128>,
) -> AlignItem {
    let (content_digest, key_digest) = match args.explicit_digest {
        Some(digest) => (digest, digest),
        None => (
            sha256_tagged(
                target_kind_tag(args.target_kind),
                args.normalized_key.as_bytes(),
            ),
            args.cached_text
                .map(|cached| cached.digest)
                .unwrap_or_else(|| sha256_bytes(args.normalized_key.as_bytes())),
        ),
    };
    let key_tokens = args
        .cached_text
        .map(|cached| Arc::clone(&cached.tokens))
        .unwrap_or_else(|| sorted_token_hashes_cached(&args.normalized_key, token_cache));
    AlignItem {
        target_kind: args.target_kind,
        document_sha256: Arc::clone(args.document_sha256),
        object_id: args.object_id,
        page: args.page,
        bbox: args.bbox,
        source_path: args.source_path,
        style_id: args.metadata.style_id,
        table_shape: args.metadata.table_shape,
        table_index: args.metadata.table_index,
        image_digest: args.metadata.image_digest,
        confidence: args.confidence,
        neighborhood: args.neighborhood,
        content_digest,
        key_digest,
        key_tokens,
        normalized_key: args.normalized_key,
        display: args.display,
    }
}

#[allow(clippy::too_many_arguments)]
fn align_item(
    target_kind: TargetKind,
    document_sha256: &Arc<str>,
    block_cache: &DocumentBlockCache,
    block: &Block,
    normalized_key: String,
    cached_text: Option<&Arc<CachedText>>,
    explicit_digest: Option<[u8; 32]>,
    display: String,
    metadata: AlignMetadata,
    token_cache: &mut FxHashMap<String, u128>,
) -> AlignItem {
    align_raw_item(
        AlignRawItemArgs {
            target_kind,
            document_sha256,
            object_id: block.id.to_string(),
            page: block.page,
            bbox: block.bbox,
            source_path: block.source.path.clone(),
            confidence: block.confidence,
            neighborhood: block_cache
                .neighborhoods
                .get(&block.id)
                .cloned()
                .unwrap_or_default(),
            normalized_key,
            cached_text,
            explicit_digest,
            display,
            metadata,
        },
        token_cache,
    )
}

fn cached_text_from_block(block: &Block, token_cache: &mut FxHashMap<String, u128>) -> CachedText {
    match &block.content {
        BlockContent::Paragraph(b) => cached_text_with_cache(&b.text, token_cache),
        BlockContent::Heading(b) => cached_text_with_cache(&b.text, token_cache),
        BlockContent::ListItem(b) => cached_text_with_cache(&b.text, token_cache),
        BlockContent::Table(t) => {
            cached_text_from_normalized(canonical_table_token_text(t), token_cache)
        }
        BlockContent::Figure(b) => cached_text_with_cache(
            b.caption
                .as_deref()
                .or(b.alt_text.as_deref())
                .unwrap_or_default(),
            token_cache,
        ),
        BlockContent::Shape(_) => cached_text_with_cache(&block.text(), token_cache),
        BlockContent::Note(b) => cached_text_with_cache(&b.text, token_cache),
        BlockContent::Unknown(b) => {
            cached_text_with_cache(b.details.as_deref().unwrap_or_default(), token_cache)
        }
    }
}

fn table_header_cached_text(
    table: &TableBlock,
    token_cache: &mut FxHashMap<String, u128>,
) -> Option<Arc<CachedText>> {
    if table.header_rows == 0 {
        return None;
    }
    let mut parts: Vec<(u32, u32, String)> = table
        .cells
        .iter()
        .filter(|cell| cell.row < table.header_rows)
        .map(|cell| (cell.row, cell.column, normalize_text(&cell.text)))
        .filter(|(_, _, text)| !text.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    parts.sort_by_key(|(row, col, _)| (*row, *col));
    let combined = parts
        .into_iter()
        .map(|(_, _, text)| text)
        .collect::<Vec<_>>()
        .join(" | ");
    let cached = cached_text_from_normalized(combined, token_cache);
    if cached.tokens.is_empty() {
        None
    } else {
        Some(Arc::new(cached))
    }
}

fn document_block_cache(
    document: &Document,
    token_cache: &mut FxHashMap<String, u128>,
) -> DocumentBlockCache {
    let block_count = document.blocks.len();
    let mut all_text: Vec<Arc<CachedText>> = Vec::with_capacity(block_count);
    let mut neighbor_text: Vec<Option<Arc<CachedText>>> = Vec::with_capacity(block_count);
    for block in &document.blocks {
        let cached = Arc::new(cached_text_from_block(block, token_cache));
        if cached.tokens.is_empty() {
            neighbor_text.push(None);
        } else {
            neighbor_text.push(Some(Arc::clone(&cached)));
        }
        all_text.push(cached);
    }
    let mut previous = vec![None; block_count];
    let mut last = None;
    for (index, value) in neighbor_text.iter().enumerate() {
        previous[index] = last.clone();
        if value.is_some() {
            last = value.clone();
        }
    }
    let mut next = vec![None; block_count];
    let mut following = None;
    for (index, value) in neighbor_text.iter().enumerate().rev() {
        next[index] = following.clone();
        if value.is_some() {
            following = value.clone();
        }
    }
    let mut page_sections: FxHashMap<u32, u32> = FxHashMap::default();
    for page in &document.pages {
        if let Some(section_index) = page.section_index {
            page_sections.insert(page.number, section_index);
        }
    }
    let mut heading_stack: Vec<(u8, String)> = Vec::new();
    let mut heading_cache: FxHashMap<String, Arc<CachedText>> = FxHashMap::default();
    let mut neighborhoods = FxHashMap::with_capacity_and_hasher(block_count, Default::default());
    let mut block_text = FxHashMap::with_capacity_and_hasher(block_count, Default::default());
    for (index, block) in document.blocks.iter().enumerate() {
        let heading_path = {
            let parent_len = match &block.content {
                BlockContent::Heading(heading) => heading_stack
                    .iter()
                    .take_while(|(level, _)| *level < heading.level)
                    .count(),
                _ => heading_stack.len(),
            };
            if parent_len == 0 {
                None
            } else {
                let joined = heading_stack[..parent_len]
                    .iter()
                    .map(|(_, title)| title.as_str())
                    .collect::<Vec<_>>()
                    .join(" > ");
                let cached = heading_cache
                    .entry(joined.clone())
                    .or_insert_with(|| Arc::new(cached_text_from_normalized(joined, token_cache)));
                if cached.tokens.is_empty() {
                    None
                } else {
                    Some(Arc::clone(cached))
                }
            }
        };
        if let BlockContent::Heading(heading) = &block.content {
            while heading_stack
                .last()
                .is_some_and(|(level, _)| *level >= heading.level)
            {
                heading_stack.pop();
            }
            let title = normalize_text(&heading.text);
            if !title.is_empty() {
                heading_stack.push((heading.level, title));
            }
        }
        let section_index = block
            .page
            .and_then(|page| page_sections.get(&page).copied());
        let table_header = match &block.content {
            BlockContent::Table(table) => table_header_cached_text(table, token_cache),
            _ => None,
        };
        neighborhoods.insert(
            block.id,
            Neighborhood {
                previous: previous[index].take(),
                next: next[index].take(),
                heading_path,
                section_index,
                table_header,
            },
        );
        block_text.insert(block.id, Arc::clone(&all_text[index]));
    }
    DocumentBlockCache {
        neighborhoods,
        block_text,
    }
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
    visual_heatmap: bool,
    emit_blink_gif: bool,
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
        visual_heatmap: false,
        emit_blink_gif: false,
        sink: inputs.sink,
    })?;
    Ok((visual, warnings))
}

const SUGGESTED_CROP_PADDING_PT: f32 = 8.0;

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
        visual_heatmap,
        emit_blink_gif,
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
    let before_spatial = SpatialSidecarIndex::build(doc_before)?;
    let after_spatial = SpatialSidecarIndex::build(doc_after)?;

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
        let (page_width_pt, page_height_pt) = match (&before_page, &after_page) {
            (Some(before), Some(after)) => (
                before.metadata().bbox.x1.max(after.metadata().bbox.x1),
                before.metadata().bbox.y1.max(after.metadata().bbox.y1),
            ),
            (Some(before), None) => (before.metadata().bbox.x1, before.metadata().bbox.y1),
            (None, Some(after)) => (after.metadata().bbox.x1, after.metadata().bbox.y1),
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
            raw_regions: Vec<DirtyComponent>,
            diff_png: Option<Vec<u8>>,
            artifact: Option<VisualDiffArtifact>,
            size_changed: bool,
            warnings: Vec<Diagnostic>,
        }
        let render_page = |mut png_writer: Option<PagePngWriter<'_>>| -> Result<
            RenderedPageOutcome,
            DocsightError,
        > {
            let mut local_warnings = Vec::new();
            let mut local_size_changed = false;
            let (changed_pixels, raw_regions) = match (&before_page, &after_page) {
                (Some(before), Some(after)) => {
                    let comparison = compare_visual_pages_banded(
                        before,
                        after,
                        width,
                        height,
                        threshold,
                        scale,
                        visual_heatmap,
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
                    (comparison.changed_pixels, comparison.dirty_components)
                }
                (Some(before), None) => {
                    if let Some(writer) = png_writer.as_mut() {
                        write_changed_rows(writer, width, height, threshold, visual_heatmap)?;
                    }
                    (
                        total_pixels,
                        vec![DirtyComponent {
                            bbox: before.metadata().bbox,
                            changed_pixels: total_pixels,
                        }],
                    )
                }
                (None, Some(after)) => {
                    if let Some(writer) = png_writer.as_mut() {
                        write_changed_rows(writer, width, height, threshold, visual_heatmap)?;
                    }
                    (
                        total_pixels,
                        vec![DirtyComponent {
                            bbox: after.metadata().bbox,
                            changed_pixels: total_pixels,
                        }],
                    )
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
                raw_regions,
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
        let (blink_gif, blink_artifact) = if emit_blink_gif {
            let (bytes, artifact) = encode_blink_gif_for_page(
                p,
                width,
                height,
                before_page.as_ref(),
                after_page.as_ref(),
                &sink,
            )?;
            (bytes, Some(artifact))
        } else {
            (None, None)
        };
        let RenderedPageOutcome {
            changed_pixels,
            raw_regions,
            diff_png,
            artifact,
            size_changed,
            warnings: local_warnings,
        } = rendered;
        let (changed_regions, dirty_regions) = build_dirty_regions(
            raw_regions,
            p,
            before_page.is_some(),
            after_page.is_some(),
            &before_spatial,
            &after_spatial,
            page_width_pt,
            page_height_pt,
        )?;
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
            dirty_regions,
            artifact,
            diff_png,
            blink_artifact,
            blink_gif,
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

struct DirtyComponent {
    bbox: Rect,
    changed_pixels: u64,
}

#[derive(Clone, Copy)]
struct ComponentStats {
    parent: usize,
    min_x: u32,
    min_y: u32,
    max_x: u32,
    max_y: u32,
    changed_pixels: u64,
}

#[derive(Clone, Copy)]
struct RowRun {
    x0: u32,
    x1: u32,
    component: usize,
}

struct DirtyRectClusterer {
    active: Vec<ComponentStats>,
    prev_runs: Vec<RowRun>,
    curr_runs: Vec<RowRun>,
    finished: Vec<ComponentStats>,
    prev_y: Option<u32>,
}

impl DirtyRectClusterer {
    fn new() -> Self {
        Self {
            active: Vec::new(),
            prev_runs: Vec::new(),
            curr_runs: Vec::new(),
            finished: Vec::new(),
            prev_y: None,
        }
    }

    fn find(slots: &mut [ComponentStats], mut node: usize) -> usize {
        while slots[node].parent != node {
            let parent = slots[node].parent;
            slots[node].parent = slots[parent].parent;
            node = parent;
        }
        node
    }

    fn union(slots: &mut [ComponentStats], a: usize, b: usize) -> Result<usize, DocsightError> {
        let ra = Self::find(slots, a);
        let rb = Self::find(slots, b);
        if ra == rb {
            return Ok(ra);
        }
        let (keep, drop) = if ra < rb { (ra, rb) } else { (rb, ra) };
        let combined_pixels = slots[keep]
            .changed_pixels
            .checked_add(slots[drop].changed_pixels)
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "changed visual diff pixels".to_owned(),
                limit: u64::MAX,
            })?;
        slots[keep].min_x = slots[keep].min_x.min(slots[drop].min_x);
        slots[keep].min_y = slots[keep].min_y.min(slots[drop].min_y);
        slots[keep].max_x = slots[keep].max_x.max(slots[drop].max_x);
        slots[keep].max_y = slots[keep].max_y.max(slots[drop].max_y);
        slots[keep].changed_pixels = combined_pixels;
        slots[drop].parent = keep;
        Ok(keep)
    }

    fn push_run(&mut self, y: u32, x0: u32, x1: u32) -> Result<(), DocsightError> {
        let id = self.active.len();
        let count = u64::from(x1 - x0) + 1;
        self.active.push(ComponentStats {
            parent: id,
            min_x: x0,
            min_y: y,
            max_x: x1,
            max_y: y,
            changed_pixels: count,
        });
        self.curr_runs.push(RowRun {
            x0,
            x1,
            component: id,
        });
        Ok(())
    }

    fn flush_active_to_finished(&mut self) {
        for index in 0..self.active.len() {
            if self.active[index].parent == index {
                self.finished.push(self.active[index]);
            }
        }
        self.active.clear();
        self.prev_runs.clear();
    }

    fn finish_row(&mut self, y: u32) -> Result<(), DocsightError> {
        if self.curr_runs.is_empty() {
            self.flush_active_to_finished();
            self.prev_y = None;
            return Ok(());
        }
        if self.prev_y.is_none_or(|prev| prev.saturating_add(1) != y) {
            let new_runs = std::mem::take(&mut self.curr_runs);
            let mut compacted = Vec::with_capacity(new_runs.len());
            let mut kept_runs = Vec::with_capacity(new_runs.len());
            for (new_idx, run) in new_runs.into_iter().enumerate() {
                let mut stats = self.active[run.component];
                stats.parent = new_idx;
                compacted.push(stats);
                kept_runs.push(RowRun {
                    x0: run.x0,
                    x1: run.x1,
                    component: new_idx,
                });
            }
            for old_idx in 0..(self.active.len().saturating_sub(kept_runs.len())) {
                if self.active[old_idx].parent == old_idx {
                    self.finished.push(self.active[old_idx]);
                }
            }
            self.active = compacted;
            self.prev_runs = kept_runs;
            self.prev_y = Some(y);
            return Ok(());
        }
        let mut prev_start = 0_usize;
        for curr_idx in 0..self.curr_runs.len() {
            let curr = self.curr_runs[curr_idx];
            while prev_start < self.prev_runs.len()
                && self.prev_runs[prev_start].x1.saturating_add(1) < curr.x0
            {
                prev_start += 1;
            }
            let curr_right = curr.x1.saturating_add(1);
            let mut prev_idx = prev_start;
            while prev_idx < self.prev_runs.len() && self.prev_runs[prev_idx].x0 <= curr_right {
                Self::union(
                    &mut self.active,
                    curr.component,
                    self.prev_runs[prev_idx].component,
                )?;
                prev_idx += 1;
            }
        }
        let mut remap: Vec<Option<usize>> = vec![None; self.active.len()];
        let mut next_active = Vec::new();
        for run in &mut self.curr_runs {
            let root = Self::find(&mut self.active, run.component);
            let mapped = if let Some(existing) = remap[root] {
                existing
            } else {
                let idx = next_active.len();
                let mut stats = self.active[root];
                stats.parent = idx;
                next_active.push(stats);
                remap[root] = Some(idx);
                idx
            };
            run.component = mapped;
        }
        for (idx, stats) in self.active.iter().enumerate() {
            if stats.parent == idx && remap[idx].is_none() {
                self.finished.push(*stats);
            }
        }
        self.active = next_active;
        std::mem::swap(&mut self.prev_runs, &mut self.curr_runs);
        self.curr_runs.clear();
        self.prev_y = Some(y);
        Ok(())
    }

    fn finish(mut self, scale: f32) -> Result<Vec<DirtyComponent>, DocsightError> {
        self.flush_active_to_finished();
        let mut components = Vec::with_capacity(self.finished.len());
        for stats in self.finished {
            let x0 = stats.min_x as f32 * scale;
            let y0 = stats.min_y as f32 * scale;
            let x1 = stats.max_x.saturating_add(1) as f32 * scale;
            let y1 = stats.max_y.saturating_add(1) as f32 * scale;
            components.push(DirtyComponent {
                bbox: Rect::new(x0, y0, x1, y1)?,
                changed_pixels: stats.changed_pixels,
            });
        }
        components.sort_by(|left, right| {
            left.bbox
                .y0
                .total_cmp(&right.bbox.y0)
                .then_with(|| left.bbox.x0.total_cmp(&right.bbox.x0))
                .then_with(|| left.bbox.y1.total_cmp(&right.bbox.y1))
                .then_with(|| left.bbox.x1.total_cmp(&right.bbox.x1))
                .then_with(|| left.changed_pixels.cmp(&right.changed_pixels))
        });
        Ok(components)
    }
}

fn compute_suggested_crop(
    bbox: Rect,
    page_width_pt: f32,
    page_height_pt: f32,
) -> Result<Rect, DocsightError> {
    let bound_w = page_width_pt.max(1e-3);
    let bound_h = page_height_pt.max(1e-3);
    let raw_x0 = (bbox.x0 - SUGGESTED_CROP_PADDING_PT).max(0.0);
    let raw_y0 = (bbox.y0 - SUGGESTED_CROP_PADDING_PT).max(0.0);
    let x1 = (bbox.x1 + SUGGESTED_CROP_PADDING_PT).min(bound_w);
    let y1 = (bbox.y1 + SUGGESTED_CROP_PADDING_PT).min(bound_h);
    let x0 = raw_x0.min(x1 - 1e-3).max(0.0);
    let y0 = raw_y0.min(y1 - 1e-3).max(0.0);
    Rect::new(x0, y0, x1.max(x0 + 1e-3), y1.max(y0 + 1e-3))
}

#[allow(clippy::too_many_arguments)]
fn build_dirty_regions(
    components: Vec<DirtyComponent>,
    page: u32,
    has_before: bool,
    has_after: bool,
    before_spatial: &SpatialSidecarIndex,
    after_spatial: &SpatialSidecarIndex,
    page_width_pt: f32,
    page_height_pt: f32,
) -> Result<(Vec<Rect>, Vec<VisualDirtyRegion>), DocsightError> {
    let mut changed_regions = Vec::with_capacity(components.len());
    let mut dirty_regions = Vec::with_capacity(components.len());
    for component in components {
        let mut before_objects = if has_before {
            before_spatial
                .query_rect(page, component.bbox)
                .into_iter()
                .map(|entry| entry.object_id.to_string())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        before_objects.sort();
        before_objects.dedup();
        let mut after_objects = if has_after {
            after_spatial
                .query_rect(page, component.bbox)
                .into_iter()
                .map(|entry| entry.object_id.to_string())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        after_objects.sort();
        after_objects.dedup();
        let suggested_crop = compute_suggested_crop(component.bbox, page_width_pt, page_height_pt)?;
        changed_regions.push(component.bbox);
        dirty_regions.push(VisualDirtyRegion {
            bbox: component.bbox,
            changed_pixels: component.changed_pixels,
            before_objects,
            after_objects,
            suggested_crop,
        });
    }
    Ok((changed_regions, dirty_regions))
}

fn heatmap_rgb(difference: u8, threshold: u8) -> [u8; 3] {
    let span = f32::from(u16::from(255_u8.saturating_sub(threshold)).max(1));
    let t = (f32::from(difference.saturating_sub(threshold)) / span).clamp(0.0, 1.0);
    if t < 0.333 {
        let u = t / 0.333;
        [
            255,
            (235.0 - 95.0 * u).round() as u8,
            (40.0 * (1.0 - u)).round() as u8,
        ]
    } else if t < 0.667 {
        let u = (t - 0.333) / 0.334;
        [
            (255.0 - 20.0 * u).round() as u8,
            (140.0 - 110.0 * u).round() as u8,
            (20.0 * u).round() as u8,
        ]
    } else {
        let u = (t - 0.667) / 0.333;
        [
            (235.0 - 25.0 * u).round() as u8,
            (30.0 * (1.0 - u)).round() as u8,
            (20.0 + 180.0 * u).round() as u8,
        ]
    }
}

struct VisualPageComparison {
    changed_pixels: u64,
    missing_pixels: u64,
    dirty_components: Vec<DirtyComponent>,
}

struct RowDiffContext {
    clusterer: DirtyRectClusterer,
    changed_pixels: u64,
    missing_pixels: u64,
    diff_row: Vec<u8>,
    width: u32,
    before_w: u32,
    after_w: u32,
    threshold: u8,
    visual_heatmap: bool,
    same_width: bool,
}

impl RowDiffContext {
    #[allow(clippy::too_many_arguments)]
    fn new(
        width: u32,
        before_w: u32,
        after_w: u32,
        threshold: u8,
        visual_heatmap: bool,
        emit_diff_row: bool,
        row_bytes: usize,
    ) -> Self {
        Self {
            clusterer: DirtyRectClusterer::new(),
            changed_pixels: 0,
            missing_pixels: 0,
            diff_row: if emit_diff_row {
                vec![245_u8; row_bytes]
            } else {
                Vec::new()
            },
            width,
            before_w,
            after_w,
            threshold,
            visual_heatmap,
            same_width: before_w == width && after_w == width,
        }
    }

    fn process_row(
        &mut self,
        y: u32,
        before_row: Option<&[u8]>,
        after_row: Option<&[u8]>,
    ) -> Result<(), DocsightError> {
        let mut run_start: Option<u32> = None;
        if self.same_width
            && self.diff_row.is_empty()
            && let (Some(b_row), Some(a_row)) = (before_row, after_row)
        {
            for (x_idx, (bp, ap)) in b_row.chunks_exact(3).zip(a_row.chunks_exact(3)).enumerate() {
                let diff = bp[0]
                    .abs_diff(ap[0])
                    .max(bp[1].abs_diff(ap[1]))
                    .max(bp[2].abs_diff(ap[2]));
                let x = x_idx as u32;
                if diff > self.threshold {
                    self.changed_pixels = self.changed_pixels.checked_add(1).ok_or_else(|| {
                        DocsightError::ResourceLimit {
                            resource: "changed visual diff pixels".to_owned(),
                            limit: u64::MAX,
                        }
                    })?;
                    if run_start.is_none() {
                        run_start = Some(x);
                    }
                } else if let Some(start) = run_start.take() {
                    self.clusterer.push_run(y, start, x - 1)?;
                }
            }
            if let Some(start) = run_start.take() {
                self.clusterer.push_run(y, start, self.width - 1)?;
            }
            self.clusterer.finish_row(y)?;
            return Ok(());
        }
        for x in 0..self.width {
            let before_rgb = before_row.and_then(|row| {
                if x < self.before_w {
                    let idx = x as usize * 3;
                    Some((row[idx], row[idx + 1], row[idx + 2]))
                } else {
                    None
                }
            });
            let after_rgb = after_row.and_then(|row| {
                if x < self.after_w {
                    let idx = x as usize * 3;
                    Some((row[idx], row[idx + 1], row[idx + 2]))
                } else {
                    None
                }
            });
            let (changed, difference, subdued_gray) = match (before_rgb, after_rgb) {
                (Some(before_px), Some(after_px)) => {
                    let difference = before_px
                        .0
                        .abs_diff(after_px.0)
                        .max(before_px.1.abs_diff(after_px.1))
                        .max(before_px.2.abs_diff(after_px.2));
                    let gray =
                        ((u16::from(before_px.0) + u16::from(before_px.1) + u16::from(before_px.2))
                            / 3) as u8;
                    (
                        difference > self.threshold,
                        difference,
                        Some(220 + (gray / 8)),
                    )
                }
                _ => {
                    self.missing_pixels = self.missing_pixels.checked_add(1).ok_or_else(|| {
                        DocsightError::ResourceLimit {
                            resource: "missing visual diff pixels".to_owned(),
                            limit: u64::MAX,
                        }
                    })?;
                    (true, 255, None)
                }
            };
            if changed {
                self.changed_pixels = self.changed_pixels.checked_add(1).ok_or_else(|| {
                    DocsightError::ResourceLimit {
                        resource: "changed visual diff pixels".to_owned(),
                        limit: u64::MAX,
                    }
                })?;
                if !self.diff_row.is_empty() {
                    let color = if self.visual_heatmap {
                        heatmap_rgb(difference, self.threshold)
                    } else {
                        [235, 40, 40]
                    };
                    let idx = x as usize * 3;
                    self.diff_row[idx] = color[0];
                    self.diff_row[idx + 1] = color[1];
                    self.diff_row[idx + 2] = color[2];
                }
                if run_start.is_none() {
                    run_start = Some(x);
                }
            } else {
                if let Some(start) = run_start.take() {
                    self.clusterer.push_run(y, start, x - 1)?;
                }
                if !self.diff_row.is_empty() {
                    let value = subdued_gray.unwrap_or(245);
                    let idx = x as usize * 3;
                    self.diff_row[idx] = value;
                    self.diff_row[idx + 1] = value;
                    self.diff_row[idx + 2] = value;
                }
            }
        }
        if let Some(start) = run_start.take() {
            self.clusterer.push_run(y, start, self.width - 1)?;
        }
        self.clusterer.finish_row(y)?;
        Ok(())
    }

    fn finish(self, scale: f32) -> Result<VisualPageComparison, DocsightError> {
        let dirty_components = self.clusterer.finish(scale)?;
        Ok(VisualPageComparison {
            changed_pixels: self.changed_pixels,
            missing_pixels: self.missing_pixels,
            dirty_components,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VisualBufferDiff {
    pub changed_pixels: u64,
    pub missing_pixels: u64,
    pub regions: Vec<Rect>,
    pub png: Option<Vec<u8>>,
}

#[allow(clippy::too_many_arguments)]
pub fn compare_visual_rgb_buffers(
    before: &[u8],
    before_width: u32,
    before_height: u32,
    after: &[u8],
    after_width: u32,
    after_height: u32,
    threshold: u8,
    scale: f32,
    emit_png: bool,
    visual_heatmap: bool,
) -> Result<VisualBufferDiff, DocsightError> {
    if !scale.is_finite() || scale <= 0.0 {
        return Err(DocsightError::InvalidArgument {
            message: "visual diff scale must be finite and positive".to_owned(),
        });
    }
    let expected_before = usize::try_from(before_width)
        .ok()
        .and_then(|w| {
            usize::try_from(before_height)
                .ok()
                .and_then(|h| w.checked_mul(h))
        })
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "visual diff raster bytes".to_owned(),
            limit: u64::from(u32::MAX) * 3,
        })?;
    let expected_after = usize::try_from(after_width)
        .ok()
        .and_then(|w| {
            usize::try_from(after_height)
                .ok()
                .and_then(|h| w.checked_mul(h))
        })
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "visual diff raster bytes".to_owned(),
            limit: u64::from(u32::MAX) * 3,
        })?;
    if before.len() != expected_before || after.len() != expected_after {
        return Err(DocsightError::InvalidArgument {
            message: "visual diff buffer length does not match declared RGB dimensions".to_owned(),
        });
    }
    let width = before_width.max(after_width);
    let height = before_height.max(after_height);
    if width == 0 || height == 0 {
        return Ok(VisualBufferDiff {
            changed_pixels: 0,
            missing_pixels: 0,
            regions: Vec::new(),
            png: None,
        });
    }
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(3))
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "visual diff raster bytes".to_owned(),
            limit: u64::from(u32::MAX) * 3,
        })?;
    let before_stride = usize::try_from(before_width)
        .ok()
        .and_then(|w| w.checked_mul(3))
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "visual diff raster bytes".to_owned(),
            limit: u64::from(u32::MAX) * 3,
        })?;
    let after_stride = usize::try_from(after_width)
        .ok()
        .and_then(|w| w.checked_mul(3))
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "visual diff raster bytes".to_owned(),
            limit: u64::from(u32::MAX) * 3,
        })?;
    let mut png_writer = if emit_png {
        Some(PngStreamWriter::new_rgb(Vec::new(), width, height)?)
    } else {
        None
    };
    let mut ctx = RowDiffContext::new(
        width,
        before_width,
        after_width,
        threshold,
        visual_heatmap,
        png_writer.is_some(),
        row_bytes,
    );
    for y in 0..height {
        let before_row = (y < before_height).then(|| {
            let start = y as usize * before_stride;
            &before[start..start + before_stride]
        });
        let after_row = (y < after_height).then(|| {
            let start = y as usize * after_stride;
            &after[start..start + after_stride]
        });
        ctx.process_row(y, before_row, after_row)?;
        if let Some(writer) = png_writer.as_mut() {
            writer.write_row(&ctx.diff_row)?;
        }
    }
    let png = match png_writer {
        Some(writer) => Some(writer.finish()?),
        None => None,
    };
    let comparison = ctx.finish(scale)?;
    let regions = comparison
        .dirty_components
        .into_iter()
        .map(|component| component.bbox)
        .collect();
    Ok(VisualBufferDiff {
        changed_pixels: comparison.changed_pixels,
        missing_pixels: comparison.missing_pixels,
        regions,
        png,
    })
}

#[allow(clippy::too_many_arguments)]
fn compare_visual_pages_banded(
    before: &docsight_render::PreparedPageRender<'_>,
    after: &docsight_render::PreparedPageRender<'_>,
    width: u32,
    height: u32,
    threshold: u8,
    scale: f32,
    visual_heatmap: bool,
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
    let mut ctx = RowDiffContext::new(
        width,
        before_w,
        after_w,
        threshold,
        visual_heatmap,
        png_writer.is_some(),
        row_bytes,
    );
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
            ctx.process_row(y, before_row, after_row)?;
            if let Some(writer) = png_writer.as_deref_mut() {
                writer.write_row(&ctx.diff_row)?;
            }
        }
        y0 += active_h;
    }
    ctx.finish(scale)
}

fn write_changed_rows(
    writer: &mut PagePngWriter<'_>,
    width: u32,
    height: u32,
    threshold: u8,
    visual_heatmap: bool,
) -> Result<(), DocsightError> {
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(3))
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "visual diff raster bytes".to_owned(),
            limit: u64::from(u32::MAX) * 3,
        })?;
    let color = if visual_heatmap {
        heatmap_rgb(255, threshold)
    } else {
        [235, 40, 40]
    };
    let mut row = vec![0_u8; row_bytes];
    for pixel in row.chunks_exact_mut(3) {
        pixel[0] = color[0];
        pixel[1] = color[1];
        pixel[2] = color[2];
    }
    for _ in 0..height {
        writer.write_row(&row)?;
    }
    Ok(())
}

const GIF_TABLE_SLOTS: usize = 8192;
const GIF_CLEAR_CODE: u16 = 256;
const GIF_EOI_CODE: u16 = 257;
const GIF_FIRST_FREE_CODE: u16 = 258;
const GIF_MAX_CODE: u16 = 4095;
const GIF_DELAY_CENTISECONDS: u16 = 50;
const GIF_WHITE_INDEX: u8 = 255;

fn build_gif_palette() -> [u8; 768] {
    let mut palette = [0_u8; 768];
    for r in 0..6_u8 {
        for g in 0..6_u8 {
            for b in 0..6_u8 {
                let idx = (usize::from(r) * 36 + usize::from(g) * 6 + usize::from(b)) * 3;
                palette[idx] = r * 51;
                palette[idx + 1] = g * 51;
                palette[idx + 2] = b * 51;
            }
        }
    }
    for k in 0..40_u16 {
        let level = ((k * 255 + 19) / 39) as u8;
        let idx = (216 + usize::from(k)) * 3;
        palette[idx] = level;
        palette[idx + 1] = level;
        palette[idx + 2] = level;
    }
    palette
}

fn quantize_rgb_to_palette(r: u8, g: u8, b: u8) -> u8 {
    let ri = ((u16::from(r) * 5 + 127) / 255) as u8;
    let gi = ((u16::from(g) * 5 + 127) / 255) as u8;
    let bi = ((u16::from(b) * 5 + 127) / 255) as u8;
    let cr = i32::from(ri * 51);
    let cg = i32::from(gi * 51);
    let cb = i32::from(bi * 51);
    let dr_c = i32::from(r) - cr;
    let dg_c = i32::from(g) - cg;
    let db_c = i32::from(b) - cb;
    let dist_cube = dr_c * dr_c + dg_c * dg_c + db_c * db_c;

    let avg = (u16::from(r) + u16::from(g) + u16::from(b) + 1) / 3;
    let gk = ((avg * 39 + 127) / 255) as u8;
    let level = i32::from(((u16::from(gk) * 255 + 19) / 39) as u8);
    let dr_g = i32::from(r) - level;
    let dg_g = i32::from(g) - level;
    let db_g = i32::from(b) - level;
    let dist_gray = dr_g * dr_g + dg_g * dg_g + db_g * db_g;

    if dist_gray < dist_cube {
        216 + gk
    } else {
        ri * 36 + gi * 6 + bi
    }
}

#[derive(Clone, Copy)]
struct GifLzwEntry {
    prefix: u16,
    suffix: u8,
    code: u16,
}

impl GifLzwEntry {
    const EMPTY: Self = Self {
        prefix: u16::MAX,
        suffix: 0,
        code: u16::MAX,
    };
}

struct GifLzwEncoder<'a, W: std::io::Write> {
    writer: &'a mut W,
    path: &'a std::path::Path,
    table: Vec<GifLzwEntry>,
    next_code: u16,
    code_size: u8,
    bit_buf: u32,
    bit_count: u8,
    sub_block: [u8; 255],
    sub_len: usize,
    prefix: Option<u16>,
}

impl<'a, W: std::io::Write> GifLzwEncoder<'a, W> {
    fn new(writer: &'a mut W, path: &'a std::path::Path) -> Result<Self, DocsightError> {
        let mut encoder = Self {
            writer,
            path,
            table: vec![GifLzwEntry::EMPTY; GIF_TABLE_SLOTS],
            next_code: GIF_FIRST_FREE_CODE,
            code_size: 9,
            bit_buf: 0,
            bit_count: 0,
            sub_block: [0_u8; 255],
            sub_len: 0,
            prefix: None,
        };
        encoder.write_all(&[8])?;
        encoder.emit_code(GIF_CLEAR_CODE)?;
        Ok(encoder)
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), DocsightError> {
        self.writer
            .write_all(bytes)
            .map_err(|source| DocsightError::Io {
                path: self.path.to_path_buf(),
                source,
            })
    }

    fn flush_sub_block(&mut self) -> Result<(), DocsightError> {
        if self.sub_len == 0 {
            return Ok(());
        }
        let len_byte = self.sub_len as u8;
        let mut chunk = [0_u8; 256];
        chunk[0] = len_byte;
        chunk[1..=self.sub_len].copy_from_slice(&self.sub_block[..self.sub_len]);
        self.sub_len = 0;
        self.write_all(&chunk[..=usize::from(len_byte)])
    }

    fn emit_byte(&mut self, byte: u8) -> Result<(), DocsightError> {
        self.sub_block[self.sub_len] = byte;
        self.sub_len += 1;
        if self.sub_len == 255 {
            self.flush_sub_block()?;
        }
        Ok(())
    }

    fn emit_code(&mut self, code: u16) -> Result<(), DocsightError> {
        self.bit_buf |= u32::from(code) << self.bit_count;
        self.bit_count += self.code_size;
        while self.bit_count >= 8 {
            self.emit_byte(self.bit_buf as u8)?;
            self.bit_buf >>= 8;
            self.bit_count -= 8;
        }
        Ok(())
    }

    fn reset_table(&mut self) {
        self.table.fill(GifLzwEntry::EMPTY);
        self.next_code = GIF_FIRST_FREE_CODE;
        self.code_size = 9;
    }

    fn hash(prefix: u16, suffix: u8) -> usize {
        let mixed = (usize::from(prefix) << 8) ^ usize::from(suffix);
        (mixed.wrapping_mul(2654435761)) & (GIF_TABLE_SLOTS - 1)
    }

    fn lookup(&self, prefix: u16, suffix: u8) -> Option<u16> {
        let mut slot = Self::hash(prefix, suffix);
        loop {
            let entry = self.table[slot];
            if entry.code == u16::MAX {
                return None;
            }
            if entry.prefix == prefix && entry.suffix == suffix {
                return Some(entry.code);
            }
            slot = (slot + 1) & (GIF_TABLE_SLOTS - 1);
        }
    }

    fn insert(&mut self, prefix: u16, suffix: u8, code: u16) {
        let mut slot = Self::hash(prefix, suffix);
        while self.table[slot].code != u16::MAX {
            slot = (slot + 1) & (GIF_TABLE_SLOTS - 1);
        }
        self.table[slot] = GifLzwEntry {
            prefix,
            suffix,
            code,
        };
    }

    fn push_pixel(&mut self, index: u8) -> Result<(), DocsightError> {
        let Some(prefix) = self.prefix else {
            self.prefix = Some(u16::from(index));
            return Ok(());
        };
        if let Some(code) = self.lookup(prefix, index) {
            self.prefix = Some(code);
            return Ok(());
        }
        self.emit_code(prefix)?;
        if self.next_code <= GIF_MAX_CODE {
            self.insert(prefix, index, self.next_code);
            if self.next_code > ((1_u16 << self.code_size) - 1) && self.code_size < 12 {
                self.code_size += 1;
            }
            self.next_code += 1;
        } else {
            self.emit_code(GIF_CLEAR_CODE)?;
            self.reset_table();
        }
        self.prefix = Some(u16::from(index));
        Ok(())
    }

    fn finish(mut self) -> Result<(), DocsightError> {
        if let Some(prefix) = self.prefix.take() {
            self.emit_code(prefix)?;
        }
        self.emit_code(GIF_EOI_CODE)?;
        if self.bit_count > 0 {
            self.emit_byte(self.bit_buf as u8)?;
            self.bit_buf = 0;
            self.bit_count = 0;
        }
        self.flush_sub_block()?;
        self.write_all(&[0])
    }
}

fn write_gif_header<W: std::io::Write>(
    writer: &mut W,
    path: &std::path::Path,
    width: u16,
    height: u16,
) -> Result<(), DocsightError> {
    let palette = build_gif_palette();
    let map_io = |source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    };
    writer.write_all(b"GIF89a").map_err(map_io)?;
    writer.write_all(&width.to_le_bytes()).map_err(map_io)?;
    writer.write_all(&height.to_le_bytes()).map_err(map_io)?;
    writer
        .write_all(&[0xF7, GIF_WHITE_INDEX, 0x00])
        .map_err(map_io)?;
    writer.write_all(&palette).map_err(map_io)?;
    writer
        .write_all(&[
            0x21, 0xFF, 0x0B, b'N', b'E', b'T', b'S', b'C', b'A', b'P', b'E', b'2', b'.', b'0',
            0x03, 0x01, 0x00, 0x00, 0x00,
        ])
        .map_err(map_io)
}

fn write_gif_frame_header<W: std::io::Write>(
    writer: &mut W,
    path: &std::path::Path,
    width: u16,
    height: u16,
) -> Result<(), DocsightError> {
    let map_io = |source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    };
    let delay = GIF_DELAY_CENTISECONDS.to_le_bytes();
    writer
        .write_all(&[0x21, 0xF9, 0x04, 0x04, delay[0], delay[1], 0x00, 0x00])
        .map_err(map_io)?;
    let w = width.to_le_bytes();
    let h = height.to_le_bytes();
    writer
        .write_all(&[0x2C, 0x00, 0x00, 0x00, 0x00, w[0], w[1], h[0], h[1], 0x00])
        .map_err(map_io)
}

fn stream_page_to_gif_frame<W: std::io::Write>(
    writer: &mut W,
    path: &std::path::Path,
    page: Option<&docsight_render::PreparedPageRender<'_>>,
    width: u32,
    height: u32,
    width_u16: u16,
    height_u16: u16,
) -> Result<(), DocsightError> {
    write_gif_frame_header(writer, path, width_u16, height_u16)?;
    let mut encoder = GifLzwEncoder::new(writer, path)?;
    match page {
        Some(rendered) => {
            let band_height = DEFAULT_BAND_HEIGHT.min(height.max(1));
            let page_w = rendered.metadata().width_px;
            let page_h = rendered.metadata().height_px;
            let stride = page_w as usize * 3;
            let mut session = rendered.band_session(band_height)?;
            let mut y0 = 0_u32;
            while y0 < height {
                let active_h = band_height.min(height - y0);
                let band = if y0 < page_h {
                    Some(session.render_band(y0, active_h.min(page_h - y0))?)
                } else {
                    None
                };
                for local_y in 0..active_h {
                    let y = y0 + local_y;
                    let row = band.and_then(|data| {
                        if y < page_h {
                            let start = local_y as usize * stride;
                            data.get(start..start + stride)
                        } else {
                            None
                        }
                    });
                    if let Some(src_row) = row {
                        let copy_w = page_w.min(width);
                        for pixel in src_row[..copy_w as usize * 3].chunks_exact(3) {
                            encoder.push_pixel(quantize_rgb_to_palette(
                                pixel[0], pixel[1], pixel[2],
                            ))?;
                        }
                        for _ in copy_w..width {
                            encoder.push_pixel(GIF_WHITE_INDEX)?;
                        }
                    } else {
                        for _ in 0..width {
                            encoder.push_pixel(GIF_WHITE_INDEX)?;
                        }
                    }
                }
                y0 += active_h;
            }
        }
        None => {
            for _ in 0..height {
                for _ in 0..width {
                    encoder.push_pixel(GIF_WHITE_INDEX)?;
                }
            }
        }
    }
    encoder.finish()
}

fn write_blink_gif_stream<W: std::io::Write>(
    writer: &mut W,
    path: &std::path::Path,
    width: u32,
    height: u32,
    before_page: Option<&docsight_render::PreparedPageRender<'_>>,
    after_page: Option<&docsight_render::PreparedPageRender<'_>>,
) -> Result<(), DocsightError> {
    let width_u16 = u16::try_from(width).map_err(|_| DocsightError::ResourceLimit {
        resource: "blink GIF width".to_owned(),
        limit: u64::from(u16::MAX),
    })?;
    let height_u16 = u16::try_from(height).map_err(|_| DocsightError::ResourceLimit {
        resource: "blink GIF height".to_owned(),
        limit: u64::from(u16::MAX),
    })?;
    write_gif_header(writer, path, width_u16, height_u16)?;
    stream_page_to_gif_frame(
        writer,
        path,
        before_page,
        width,
        height,
        width_u16,
        height_u16,
    )?;
    stream_page_to_gif_frame(
        writer, path, after_page, width, height, width_u16, height_u16,
    )?;
    writer
        .write_all(&[0x3B])
        .map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })
}

fn encode_blink_gif_for_page(
    page: u32,
    width: u32,
    height: u32,
    before_page: Option<&docsight_render::PreparedPageRender<'_>>,
    after_page: Option<&docsight_render::PreparedPageRender<'_>>,
    sink: &VisualDiffSink<'_>,
) -> Result<(Option<Vec<u8>>, VisualDiffArtifact), DocsightError> {
    let relative_path = format!("blink_p{page:04}.gif");
    match sink {
        VisualDiffSink::Memory => {
            let mut buffer = Vec::new();
            let virtual_path = std::path::Path::new(&relative_path);
            write_blink_gif_stream(
                &mut buffer,
                virtual_path,
                width,
                height,
                before_page,
                after_page,
            )?;
            let bytes = u64::try_from(buffer.len()).map_err(|_| DocsightError::ResourceLimit {
                resource: "blink GIF artifact bytes".to_owned(),
                limit: u64::MAX,
            })?;
            let artifact = VisualDiffArtifact {
                relative_path,
                media_type: "image/gif".to_owned(),
                bytes,
                sha256: sha256_hex(&buffer),
                width_px: width,
                height_px: height,
            };
            Ok((Some(buffer), artifact))
        }
        VisualDiffSink::Directory(dir) => {
            let path = dir.join(&relative_path);
            let (bytes, sha256) = write_file_atomic(&path, |file| {
                let mut hashing = HashingWrite::new(std::io::BufWriter::new(file), path.clone());
                write_blink_gif_stream(
                    &mut hashing,
                    &path,
                    width,
                    height,
                    before_page,
                    after_page,
                )?;
                hashing.finish()
            })?;
            let artifact = VisualDiffArtifact {
                relative_path,
                media_type: "image/gif".to_owned(),
                bytes,
                sha256,
                width_px: width,
                height_px: height,
            };
            Ok((None, artifact))
        }
        VisualDiffSink::StagedDirectory(dir) => {
            let path = dir.join(&relative_path);
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|source| DocsightError::Io {
                    path: path.clone(),
                    source,
                })?;
            let (bytes, sha256) = {
                let mut hashing =
                    HashingWrite::new(std::io::BufWriter::new(&mut file), path.clone());
                write_blink_gif_stream(
                    &mut hashing,
                    &path,
                    width,
                    height,
                    before_page,
                    after_page,
                )?;
                hashing.finish()?
            };
            file.sync_all()
                .map_err(|source| DocsightError::Io { path, source })?;
            let artifact = VisualDiffArtifact {
                relative_path,
                media_type: "image/gif".to_owned(),
                bytes,
                sha256,
                width_px: width,
                height_px: height,
            };
            Ok((None, artifact))
        }
    }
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
        sorted_token_hashes_cached, text_similarity,
    };
    use docsight_core::{
        Block, BlockContent, BlockKind, Document, DocumentFormat, DocumentMetadata, FxHashMap,
        IrVersion, LayoutFlags, ObjectId, Page, ParagraphBlock, Rect, Section, SourceSpan,
        TableBlock, TableCell, TrackedChanges,
    };
    use std::collections::BTreeSet;
    use std::sync::Arc;

    fn item(key: &str) -> AlignItem {
        item_with(&format!("obj_{key}"), &format!("source/{key}"), key)
    }

    fn item_with(object_id: &str, source_path: &str, key: &str) -> AlignItem {
        let normalized = normalize_text(key);
        let tokens = sorted_token_hashes_cached(&normalized, &mut FxHashMap::default());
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
                visual_heatmap: false,
                emit_blink_gif: false,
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
                visual_heatmap: false,
                emit_blink_gif: false,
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

#[cfg(test)]
mod extended_diff_tests {
    use super::{
        ChangeKind, DiffOptions, DirtyRectClusterer, GifLzwEncoder, VisualDiffPreparedInputs,
        VisualDiffSink, build_gif_palette, diff_documents, diff_semantic, diff_visual_prepared,
        quantize_rgb_to_palette, write_blink_gif_stream,
    };
    use docsight_core::{
        Block, BlockContent, BlockKind, Comment, DocsightError, Document, DocumentFormat,
        DocumentMetadata, DocumentSource, Hyperlink, IrVersion, LayoutFlags, ListItemBlock,
        NoteBlock, NoteKind, ObjectId, Overlay, OverlayKind, Page, Rect, Section, ShapeBlock,
        SourceSpan, TrackedChangeKind, TrackedChangeRecord, TrackedChanges, UnknownBlock,
    };
    use docsight_render::PreparedDocument;
    use std::path::Path;

    fn make_block(
        digest: &str,
        path: &str,
        page: u32,
        bbox: Rect,
        order: u32,
        content: BlockContent,
    ) -> Result<Block, DocsightError> {
        let (prefix, kind) = match &content {
            BlockContent::Paragraph(_) => ("p", BlockKind::Paragraph),
            BlockContent::Heading(_) => ("h", BlockKind::Heading),
            BlockContent::ListItem(_) => ("li", BlockKind::ListItem),
            BlockContent::Table(_) => ("tbl", BlockKind::Table),
            BlockContent::Figure(_) => ("fig", BlockKind::Figure),
            BlockContent::Shape(_) => ("shp", BlockKind::Shape),
            BlockContent::Note(_) => ("note", BlockKind::Note),
            BlockContent::Unknown(_) => ("unk", BlockKind::Unknown),
        };
        Ok(Block {
            id: ObjectId::new(prefix, digest, path)?,
            kind,
            page: Some(page),
            bbox: Some(bbox),
            z_index: 0,
            reading_order: order,
            source: SourceSpan::new(path),
            confidence: 1.0,
            flags: LayoutFlags::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content,
        })
    }

    fn make_doc(
        doc_id: &str,
        digest: String,
        blocks: Vec<Block>,
        overlays: Vec<Overlay>,
        links: Vec<Hyperlink>,
        comments: Vec<Comment>,
        tracked_changes: TrackedChanges,
    ) -> Result<Document, DocsightError> {
        let last_block_id = blocks.last().map(|block| block.id);
        let block_ids = blocks.iter().map(|block| block.id).collect();
        Ok(Document {
            version: IrVersion::current(),
            id: doc_id.to_owned(),
            sha256: digest.clone(),
            format: DocumentFormat::Docx,
            size_bytes: 1,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: vec![Section {
                id: ObjectId::new("sec", &digest, "/body/sect[1]")?,
                section_index: 1,
                page_width_pt: Some(200.0),
                page_height_pt: Some(200.0),
                margin_top_pt: Some(10.0),
                margin_right_pt: Some(10.0),
                margin_bottom_pt: Some(10.0),
                margin_left_pt: Some(10.0),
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
                width_pt: 200.0,
                height_pt: 200.0,
                rotation: 0,
                user_unit: 1.0,
                section_index: Some(1),
                block_ids,
                continued_block_ids: Vec::new(),
                overlays,
            }],
            blocks,
            resources: Vec::new(),
            links,
            comments,
            tracked_changes,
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
        })
    }

    fn build_two_rect_pdf(
        second_rect_present: bool,
        first_fill: &str,
        second_fill: &str,
    ) -> Vec<u8> {
        let mut content = format!("q {first_fill} rg 10 170 20 20 re f Q");
        if second_rect_present {
            content.push_str(&format!(" q {second_fill} rg 140 20 30 30 re f Q"));
        }
        build_single_page_pdf(200, 200, content.into_bytes())
    }

    fn build_single_page_pdf(width: u32, height: u32, content: Vec<u8>) -> Vec<u8> {
        let objects = [
            ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
            ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
            (
                format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Resources << >> /Contents 4 0 R >>"
                ),
                None,
            ),
            (format!("<< /Length {} >>", content.len()), Some(content)),
        ];
        assemble_pdf(&objects)
    }

    fn build_two_page_pdf(width: u32, height: u32) -> Vec<u8> {
        let content = b"q 0 0 0 rg 10 10 20 20 re f Q".to_vec();
        let objects = [
            ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
            (
                "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_owned(),
                None,
            ),
            (
                format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Resources << >> /Contents 5 0 R >>"
                ),
                None,
            ),
            (
                format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Resources << >> /Contents 5 0 R >>"
                ),
                None,
            ),
            (format!("<< /Length {} >>", content.len()), Some(content)),
        ];
        assemble_pdf(&objects)
    }

    fn assemble_pdf(objects: &[(String, Option<Vec<u8>>)]) -> Vec<u8> {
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

    fn decode_gif_lzw(data: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
        let min_code_size = *data.first().ok_or("missing min code size")?;
        if min_code_size != 8 {
            return Err(format!("unexpected min code size {min_code_size}"));
        }
        let mut compressed = Vec::new();
        let mut pos = 1_usize;
        loop {
            let len = usize::from(*data.get(pos).ok_or("truncated sub-block length")?);
            pos += 1;
            if len == 0 {
                break;
            }
            let end = pos + len;
            compressed.extend_from_slice(data.get(pos..end).ok_or("truncated sub-block")?);
            pos = end;
        }
        let clear = 256_u16;
        let eoi = 257_u16;
        let mut bit_pos = 0_usize;
        let mut code_size = 9_usize;
        let mut dict: Vec<Vec<u8>> = (0..=255).map(|b| vec![b as u8]).collect();
        dict.push(Vec::new());
        dict.push(Vec::new());
        let mut prev: Option<Vec<u8>> = None;
        let mut out = Vec::with_capacity(expected_len);
        let read_code = |bits: &[u8], bp: &mut usize, width: usize| -> Result<u16, String> {
            let mut value = 0_u32;
            for shift in 0..width {
                let byte_idx = *bp / 8;
                let bit_idx = *bp % 8;
                let byte = *bits
                    .get(byte_idx)
                    .ok_or("unexpected end of LZW bitstream")?;
                if ((byte >> bit_idx) & 1) != 0 {
                    value |= 1_u32 << shift;
                }
                *bp += 1;
            }
            Ok(value as u16)
        };
        loop {
            let code = read_code(&compressed, &mut bit_pos, code_size)?;
            if code == clear {
                dict.truncate(258);
                code_size = 9;
                prev = None;
                continue;
            }
            if code == eoi {
                break;
            }
            let entry = if usize::from(code) < dict.len() {
                dict[usize::from(code)].clone()
            } else if usize::from(code) == dict.len() {
                let p = prev.as_ref().ok_or("invalid LZW self-reference")?;
                let mut e = p.clone();
                e.push(p[0]);
                e
            } else {
                return Err(format!("LZW code {code} exceeds dict len {}", dict.len()));
            };
            out.extend_from_slice(&entry);
            if let Some(p) = prev
                && dict.len() < 4096
            {
                let mut combined = p;
                combined.push(entry[0]);
                dict.push(combined);
                if dict.len() == (1_usize << code_size) && code_size < 12 {
                    code_size += 1;
                }
            }
            prev = Some(entry);
        }
        Ok(out)
    }

    #[test]
    fn semantic_diff_covers_extended_ir_types() -> Result<(), Box<dyn std::error::Error>> {
        let da = "a".repeat(64);
        let db = "b".repeat(64);
        let r1 = Rect::new(10.0, 10.0, 80.0, 30.0)?;
        let r2 = Rect::new(10.0, 50.0, 120.0, 90.0)?;
        let r3 = Rect::new(20.0, 60.0, 130.0, 100.0)?;

        let before_blocks = vec![
            make_block(
                &da,
                "/body/li[1]",
                1,
                r1,
                1,
                BlockContent::ListItem(ListItemBlock {
                    numbering_id: Some("1".to_owned()),
                    marker_format: None,
                    level: 0,
                    marker: Some("1.".to_owned()),
                    format: Some("decimal".to_owned()),
                    pattern: Some("%1.".to_owned()),
                    ordered: Some(true),
                    text: "Review quarterly financial summary".to_owned(),
                    style_id: Some("ListParagraph".to_owned()),
                }),
            )?,
            make_block(
                &da,
                "/body/shp[1]",
                1,
                r2,
                2,
                BlockContent::Shape(ShapeBlock {
                    shape_type: "rect".to_owned(),
                    label: Some("Primary workflow box".to_owned()),
                    ..Default::default()
                }),
            )?,
            make_block(
                &da,
                "/word/footnotes.xml::note[1]",
                1,
                r1,
                3,
                BlockContent::Note(NoteBlock {
                    kind: NoteKind::Footnote,
                    note_id: "1".to_owned(),
                    text: "Preliminary source estimate for fiscal year".to_owned(),
                    anchor_path: Some("/body/p[1]".to_owned()),
                }),
            )?,
            make_block(
                &da,
                "/body/custom[1]",
                1,
                r1,
                4,
                BlockContent::Unknown(UnknownBlock {
                    raw_tag: "x:diagram".to_owned(),
                    details: Some("opaque node alpha".to_owned()),
                }),
            )?,
        ];
        let before_block_id = before_blocks[0].id;
        let after_blocks = vec![
            make_block(
                &db,
                "/body/li[1]",
                1,
                r1,
                1,
                BlockContent::ListItem(ListItemBlock {
                    numbering_id: Some("1".to_owned()),
                    marker_format: None,
                    level: 1,
                    marker: Some("1.".to_owned()),
                    format: Some("decimal".to_owned()),
                    pattern: Some("%1.".to_owned()),
                    ordered: Some(true),
                    text: "Review quarterly financial summary".to_owned(),
                    style_id: Some("ListParagraph".to_owned()),
                }),
            )?,
            make_block(
                &db,
                "/body/shp[1]",
                1,
                r3,
                2,
                BlockContent::Shape(ShapeBlock {
                    shape_type: "rect".to_owned(),
                    label: Some("Primary workflow box".to_owned()),
                    ..Default::default()
                }),
            )?,
            make_block(
                &db,
                "/word/footnotes.xml::note[1]",
                1,
                r1,
                3,
                BlockContent::Note(NoteBlock {
                    kind: NoteKind::Footnote,
                    note_id: "1".to_owned(),
                    text: "Audited source estimate for fiscal year".to_owned(),
                    anchor_path: Some("/body/p[1]".to_owned()),
                }),
            )?,
            make_block(
                &db,
                "/body/custom[1]",
                1,
                r1,
                4,
                BlockContent::Unknown(UnknownBlock {
                    raw_tag: "x:diagram".to_owned(),
                    details: Some("opaque node beta".to_owned()),
                }),
            )?,
        ];
        let after_block_id = after_blocks[0].id;

        let before = make_doc(
            "doc_before",
            da.clone(),
            before_blocks,
            vec![Overlay {
                id: ObjectId::new("ovl", &da, "/header[1]")?,
                kind: OverlayKind::Header,
                page: 1,
                bbox: Some(r1),
                text: "Draft Header Report".to_owned(),
                source: SourceSpan::new("/word/header1.xml"),
                subtype: None,
                author: None,
                subject: None,
                modified: None,
                in_reply_to: None,
                quad_points: Vec::new(),
                confidence: None,
            }],
            vec![Hyperlink {
                id: ObjectId::new("lnk", &da, "/body/lnk[1]")?,
                text: "Reference portal".to_owned(),
                target: "https://example.org/old".to_owned(),
                is_external: true,
                page: Some(1),
                bbox: Some(r1),
                anchor_path: Some("/body/p[1]".to_owned()),
                source: SourceSpan::new("/body/p[1]/hyperlink[1]"),
            }],
            vec![Comment {
                id: ObjectId::new("cmt", &da, "/comments/1")?,
                author: Some("Alice".to_owned()),
                date: Some("2026-01-10T09:00:00Z".to_owned()),
                text: "Please verify this total figure carefully".to_owned(),
                page: Some(1),
                anchor_path: Some("/body/p[1]".to_owned()),
                source: SourceSpan::new("/word/comments.xml::comment[1]"),
            }],
            TrackedChanges {
                insertions: 1,
                deletions: 1,
                records: vec![
                    TrackedChangeRecord {
                        id: "tc_1".to_owned(),
                        kind: TrackedChangeKind::Insert,
                        author: Some("Alice".to_owned()),
                        date: Some("2026-01-10T10:00:00Z".to_owned()),
                        text: "added revenue note".to_owned(),
                        block_id: Some(before_block_id),
                    },
                    TrackedChangeRecord {
                        id: "tc_2".to_owned(),
                        kind: TrackedChangeKind::Delete,
                        author: Some("Bob".to_owned()),
                        date: Some("2026-01-10T11:00:00Z".to_owned()),
                        text: "obsolete forecast line".to_owned(),
                        block_id: Some(before_block_id),
                    },
                ],
            },
        )?;

        let after = make_doc(
            "doc_after",
            db.clone(),
            after_blocks,
            vec![
                Overlay {
                    id: ObjectId::new("ovl", &db, "/header[1]")?,
                    kind: OverlayKind::Header,
                    page: 1,
                    bbox: Some(r1),
                    text: "Final Header Report".to_owned(),
                    source: SourceSpan::new("/word/header1.xml"),
                    subtype: None,
                    author: None,
                    subject: None,
                    modified: None,
                    in_reply_to: None,
                    quad_points: Vec::new(),
                    confidence: None,
                },
                Overlay {
                    id: ObjectId::new("ovl", &db, "/watermark[1]")?,
                    kind: OverlayKind::Watermark,
                    page: 1,
                    bbox: Some(r2),
                    text: "CONFIDENTIAL".to_owned(),
                    source: SourceSpan::new("/word/header2.xml"),
                    subtype: Some("stamp".to_owned()),
                    author: Some("System".to_owned()),
                    subject: None,
                    modified: None,
                    in_reply_to: None,
                    quad_points: Vec::new(),
                    confidence: None,
                },
            ],
            vec![Hyperlink {
                id: ObjectId::new("lnk", &db, "/body/lnk[1]")?,
                text: "Reference portal".to_owned(),
                target: "https://example.org/new".to_owned(),
                is_external: true,
                page: Some(1),
                bbox: Some(r1),
                anchor_path: Some("/body/p[1]".to_owned()),
                source: SourceSpan::new("/body/p[1]/hyperlink[1]"),
            }],
            vec![Comment {
                id: ObjectId::new("cmt", &db, "/comments/1")?,
                author: Some("Alice".to_owned()),
                date: Some("2026-01-11T09:00:00Z".to_owned()),
                text: "Please verify this total figure carefully".to_owned(),
                page: Some(1),
                anchor_path: Some("/body/p[1]".to_owned()),
                source: SourceSpan::new("/word/comments.xml::comment[1]"),
            }],
            TrackedChanges {
                insertions: 1,
                deletions: 1,
                records: vec![
                    TrackedChangeRecord {
                        id: "tc_1".to_owned(),
                        kind: TrackedChangeKind::Insert,
                        author: Some("Alice".to_owned()),
                        date: Some("2026-01-10T10:00:00Z".to_owned()),
                        text: "added revenue note".to_owned(),
                        block_id: Some(after_block_id),
                    },
                    TrackedChangeRecord {
                        id: "tc_2".to_owned(),
                        kind: TrackedChangeKind::Delete,
                        author: Some("Carol".to_owned()),
                        date: Some("2026-01-11T11:00:00Z".to_owned()),
                        text: "obsolete forecast line".to_owned(),
                        block_id: Some(after_block_id),
                    },
                ],
            },
        )?;

        let self_diff = diff_semantic(&before, &before)?;
        assert_eq!(self_diff.semantic.total_changes, 0);

        let outcome = diff_semantic(&before, &after)?;
        let semantic = outcome.semantic;
        assert_eq!(semantic.list_items.modified, 1);
        assert_eq!(semantic.shapes.modified, 1);
        assert_eq!(semantic.notes.modified, 1);
        assert_eq!(semantic.unknowns.modified, 1);
        assert_eq!(semantic.overlays.modified, 1);
        assert_eq!(semantic.overlays.added, 1);
        assert_eq!(semantic.hyperlinks.modified, 1);
        assert_eq!(semantic.comments.modified, 1);
        assert_eq!(semantic.tracked_changes.modified, 1);
        assert_eq!(semantic.total_changes, 9);

        let tc_record = semantic
            .records
            .iter()
            .find(|r| r.target_type == "tracked_change")
            .ok_or("missing tracked_change record")?;
        assert_eq!(tc_record.kind, ChangeKind::Modified);
        assert!(
            tc_record
                .before
                .as_deref()
                .is_some_and(|text| text.contains("deleted=\"obsolete forecast line\"")
                    && text.contains("author=Bob"))
        );
        assert!(tc_record.after.as_deref().is_some_and(
            |text| text.contains("author=Carol") && text.contains("date=2026-01-11T11:00:00Z")
        ));

        let roundtrip: super::SemanticDiff =
            serde_json::from_slice(&serde_json::to_vec(&semantic)?)?;
        assert_eq!(roundtrip, semantic);
        Ok(())
    }

    #[test]
    fn dirty_rect_clusterer_handles_separated_diagonal_and_u_shapes() -> Result<(), DocsightError> {
        let mut separated = DirtyRectClusterer::new();
        for y in 2..=5 {
            separated.push_run(y, 2, 5)?;
            separated.finish_row(y)?;
        }
        for y in 10..=14 {
            separated.push_run(y, 20, 24)?;
            separated.finish_row(y)?;
        }
        let comps = separated.finish(1.0)?;
        assert_eq!(comps.len(), 2);
        assert_eq!(comps[0].bbox, Rect::new(2.0, 2.0, 6.0, 6.0)?);
        assert_eq!(comps[0].changed_pixels, 16);
        assert_eq!(comps[1].bbox, Rect::new(20.0, 10.0, 25.0, 15.0)?);
        assert_eq!(comps[1].changed_pixels, 25);

        let mut diagonal = DirtyRectClusterer::new();
        diagonal.push_run(1, 1, 1)?;
        diagonal.finish_row(1)?;
        diagonal.push_run(2, 2, 2)?;
        diagonal.finish_row(2)?;
        diagonal.push_run(3, 3, 3)?;
        diagonal.finish_row(3)?;
        let diag_comps = diagonal.finish(1.0)?;
        assert_eq!(diag_comps.len(), 1);
        assert_eq!(diag_comps[0].bbox, Rect::new(1.0, 1.0, 4.0, 4.0)?);
        assert_eq!(diag_comps[0].changed_pixels, 3);

        let mut gap = DirtyRectClusterer::new();
        gap.push_run(1, 1, 1)?;
        gap.push_run(1, 3, 3)?;
        gap.finish_row(1)?;
        let gap_comps = gap.finish(1.0)?;
        assert_eq!(gap_comps.len(), 2);

        let mut u_shape = DirtyRectClusterer::new();
        u_shape.push_run(0, 0, 1)?;
        u_shape.push_run(0, 4, 5)?;
        u_shape.finish_row(0)?;
        u_shape.push_run(1, 0, 1)?;
        u_shape.push_run(1, 4, 5)?;
        u_shape.finish_row(1)?;
        u_shape.push_run(2, 0, 5)?;
        u_shape.finish_row(2)?;
        let u_comps = u_shape.finish(1.0)?;
        assert_eq!(u_comps.len(), 1);
        assert_eq!(u_comps[0].bbox, Rect::new(0.0, 0.0, 6.0, 3.0)?);
        assert_eq!(u_comps[0].changed_pixels, 14);
        Ok(())
    }

    #[test]
    fn visual_diff_reports_distinct_dirty_regions_rtree_objects_and_clamped_crops()
    -> Result<(), Box<dyn std::error::Error>> {
        let before_src = DocumentSource::from_bytes(build_two_rect_pdf(false, "0 0 0", "0 0 0"))?;
        let after_content = b"q 0 0 0 rg 0 180 20 20 re f Q q 0.6 0.6 0.6 rg 140 20 30 30 re f Q";
        let after_src =
            DocumentSource::from_bytes(build_single_page_pdf(200, 200, after_content.to_vec()))?;

        let prepared_before = PreparedDocument::open(&before_src, None)?;
        let prepared_after = PreparedDocument::open(&after_src, None)?;
        let mut doc_before = prepared_before.document()?.clone();
        let mut doc_after = prepared_after.document()?.clone();
        let corner_block = make_block(
            &doc_after.sha256,
            "/pdf/corner",
            1,
            Rect::new(0.0, 0.0, 25.0, 25.0)?,
            1,
            BlockContent::Shape(ShapeBlock {
                shape_type: "rect".to_owned(),
                label: Some("corner".to_owned()),
                ..Default::default()
            }),
        )?;
        let lower_block = make_block(
            &doc_after.sha256,
            "/pdf/lower",
            1,
            Rect::new(135.0, 145.0, 175.0, 185.0)?,
            2,
            BlockContent::Shape(ShapeBlock {
                shape_type: "rect".to_owned(),
                label: Some("lower".to_owned()),
                ..Default::default()
            }),
        )?;
        let before_only = make_block(
            &doc_before.sha256,
            "/pdf/orig",
            1,
            Rect::new(5.0, 5.0, 35.0, 35.0)?,
            1,
            BlockContent::Shape(ShapeBlock {
                shape_type: "rect".to_owned(),
                label: Some("orig".to_owned()),
                ..Default::default()
            }),
        )?;
        let corner_id = corner_block.id.to_string();
        let lower_id = lower_block.id.to_string();
        let before_only_id = before_only.id.to_string();
        doc_before.blocks.push(before_only);
        doc_after.blocks.push(corner_block);
        doc_after.blocks.push(lower_block);

        let (visual_flat, _, _) = diff_visual_prepared(VisualDiffPreparedInputs {
            prepared_before: &prepared_before,
            prepared_after: &prepared_after,
            doc_before: &doc_before,
            doc_after: &doc_after,
            dpi: 72,
            threshold: 4,
            emit_visual_artifacts: true,
            visual_heatmap: false,
            emit_blink_gif: false,
            sink: VisualDiffSink::Memory,
        })?;
        let page = &visual_flat.page_diffs[0];
        assert!(page.changed_regions.len() >= 2);
        assert_eq!(page.dirty_regions.len(), page.changed_regions.len());
        assert!(page.dirty_regions.iter().any(|region| {
            region.before_objects.contains(&before_only_id)
                && region.after_objects.contains(&corner_id)
                && region.suggested_crop.x0 == 0.0
                && region.suggested_crop.y0 == 0.0
        }));
        assert!(
            page.dirty_regions
                .iter()
                .any(|region| region.after_objects.contains(&lower_id)
                    && region.suggested_crop.x0 >= 0.0
                    && region.suggested_crop.x1 <= 200.0
                    && region.suggested_crop.y1 <= 200.0)
        );

        let (visual_heat, _, _) = diff_visual_prepared(VisualDiffPreparedInputs {
            prepared_before: &prepared_before,
            prepared_after: &prepared_after,
            doc_before: &doc_before,
            doc_after: &doc_after,
            dpi: 72,
            threshold: 4,
            emit_visual_artifacts: true,
            visual_heatmap: true,
            emit_blink_gif: true,
            sink: VisualDiffSink::Memory,
        })?;
        let heat_page = &visual_heat.page_diffs[0];
        let flat_png = page.diff_png.as_deref().ok_or("missing flat png")?;
        let heat_png = heat_page.diff_png.as_deref().ok_or("missing heat png")?;
        assert!(heat_png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_ne!(flat_png, heat_png);
        let blink_bytes = heat_page.blink_gif.as_deref().ok_or("missing blink gif")?;
        assert!(blink_bytes.starts_with(b"GIF89a"));
        assert_eq!(blink_bytes.last().copied(), Some(0x3B));
        let blink_artifact = heat_page
            .blink_artifact
            .as_ref()
            .ok_or("missing blink artifact")?;
        assert_eq!(blink_artifact.media_type, "image/gif");
        assert_eq!(blink_artifact.relative_path, "blink_p0001.gif");

        let (visual_heat_repeat, _, _) = diff_visual_prepared(VisualDiffPreparedInputs {
            prepared_before: &prepared_before,
            prepared_after: &prepared_after,
            doc_before: &doc_before,
            doc_after: &doc_after,
            dpi: 72,
            threshold: 4,
            emit_visual_artifacts: true,
            visual_heatmap: true,
            emit_blink_gif: true,
            sink: VisualDiffSink::Memory,
        })?;
        assert_eq!(
            visual_heat_repeat.page_diffs[0].diff_png.as_deref(),
            Some(heat_png)
        );
        assert_eq!(
            visual_heat_repeat.page_diffs[0].blink_gif.as_deref(),
            Some(blink_bytes)
        );

        let one_page = DocumentSource::from_bytes(build_single_page_pdf(
            100,
            100,
            b"q 0 0 0 rg 10 10 20 20 re f Q".to_vec(),
        ))?;
        let two_page = DocumentSource::from_bytes(build_two_page_pdf(100, 100))?;
        let p_one = PreparedDocument::open(&one_page, None)?;
        let p_two = PreparedDocument::open(&two_page, None)?;
        let (extra_visual, _, _) = diff_visual_prepared(VisualDiffPreparedInputs {
            prepared_before: &p_one,
            prepared_after: &p_two,
            doc_before: p_one.document()?,
            doc_after: p_two.document()?,
            dpi: 72,
            threshold: 0,
            emit_visual_artifacts: false,
            visual_heatmap: false,
            emit_blink_gif: false,
            sink: VisualDiffSink::Memory,
        })?;
        let added_page = &extra_visual.page_diffs[1];
        assert_eq!(added_page.dirty_regions.len(), 1);
        assert_eq!(added_page.dirty_regions[0].changed_pixels, 10_000);
        assert_eq!(
            added_page.dirty_regions[0].suggested_crop,
            Rect::new(0.0, 0.0, 100.0, 100.0)?
        );
        assert!(added_page.diff_png.is_none());
        assert!(added_page.blink_gif.is_none());

        assert!(matches!(
            diff_documents(
                &before_src,
                &after_src,
                &DiffOptions {
                    visual: false,
                    visual_heatmap: true,
                    ..DiffOptions::default()
                },
            ),
            Err(DocsightError::InvalidArgument { .. })
        ));
        assert!(matches!(
            diff_documents(
                &before_src,
                &after_src,
                &DiffOptions {
                    visual: false,
                    emit_blink_gif: true,
                    ..DiffOptions::default()
                },
            ),
            Err(DocsightError::InvalidArgument { .. })
        ));
        Ok(())
    }

    #[test]
    fn gif_lzw_round_trips_beyond_clear_code_and_two_frame_blink()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut pixels = Vec::with_capacity(20_000);
        let mut seed = 0x1234_5678_9abc_def0_u64;
        for _ in 0..20_000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            pixels.push((seed >> 56) as u8);
        }
        let mut encoded = Vec::new();
        {
            let mut encoder = GifLzwEncoder::new(&mut encoded, Path::new("test.gif"))?;
            for &px in &pixels {
                encoder.push_pixel(px)?;
            }
            encoder.finish()?;
        }
        let decoded = decode_gif_lzw(&encoded, pixels.len())?;
        assert_eq!(decoded, pixels);

        let before_src = DocumentSource::from_bytes(build_two_rect_pdf(false, "0 0 0", "0 0 0"))?;
        let after_src =
            DocumentSource::from_bytes(build_two_rect_pdf(true, "0.9 0.1 0.1", "0.1 0.1 0.9"))?;
        let p_before = PreparedDocument::open(&before_src, None)?;
        let p_after = PreparedDocument::open(&after_src, None)?;
        let r_before = docsight_render::prepare_page_render(
            &p_before,
            &docsight_render::RenderRequest {
                target: docsight_render::RenderTarget::Page { page: 1 },
                dpi: 36,
            },
        )?;
        let r_after = docsight_render::prepare_page_render(
            &p_after,
            &docsight_render::RenderRequest {
                target: docsight_render::RenderTarget::Page { page: 1 },
                dpi: 36,
            },
        )?;
        let w = r_before.metadata().width_px;
        let h = r_before.metadata().height_px;
        let mut gif = Vec::new();
        write_blink_gif_stream(
            &mut gif,
            Path::new("blink.gif"),
            w,
            h,
            Some(&r_before),
            Some(&r_after),
        )?;
        assert_eq!(&gif[..6], b"GIF89a");
        assert_eq!(gif[10], 0xF7);
        assert_eq!(&gif[781..795], b"\x21\xFF\x0BNETSCAPE2.0");
        let palette = build_gif_palette();
        assert_eq!(&gif[13..781], &palette[..]);
        assert_eq!(gif.last().copied(), Some(0x3B));

        let mut cursor = 800_usize;
        let mut frame_pixels = Vec::new();
        for _ in 0..2 {
            assert_eq!(&gif[cursor..cursor + 4], &[0x21, 0xF9, 0x04, 0x04]);
            assert_eq!(u16::from_le_bytes([gif[cursor + 4], gif[cursor + 5]]), 50);
            cursor += 8;
            assert_eq!(gif[cursor], 0x2C);
            cursor += 10;
            let start = cursor;
            cursor += 1;
            loop {
                let len = usize::from(gif[cursor]);
                cursor += 1;
                if len == 0 {
                    break;
                }
                cursor += len;
            }
            frame_pixels.push(decode_gif_lzw(&gif[start..cursor], (w * h) as usize)?);
        }
        assert_eq!(cursor + 1, gif.len());
        assert_ne!(frame_pixels[0], frame_pixels[1]);

        let quant_white = quantize_rgb_to_palette(255, 255, 255);
        assert!(frame_pixels[0].contains(&quant_white));
        let mut s_before = r_before.band_session(h)?;
        let band_before = s_before.render_band(0, h)?;
        let expected_before: Vec<u8> = band_before
            .chunks_exact(3)
            .map(|px| quantize_rgb_to_palette(px[0], px[1], px[2]))
            .collect();
        assert_eq!(frame_pixels[0], expected_before);
        let mut s_after = r_after.band_session(h)?;
        let band_after = s_after.render_band(0, h)?;
        let expected_after: Vec<u8> = band_after
            .chunks_exact(3)
            .map(|px| quantize_rgb_to_palette(px[0], px[1], px[2]))
            .collect();
        assert_eq!(frame_pixels[1], expected_after);
        Ok(())
    }
}

#[cfg(test)]
mod structural_lineage_precision_tests {
    use super::{ChangeKind, LineageStatus, diff_semantic};
    use docsight_core::{
        Block, BlockContent, BlockKind, Document, DocumentFormat, DocumentMetadata, HeadingBlock,
        IrVersion, LayoutFlags, ObjectId, Page, ParagraphBlock, Rect, Section, SourceSpan,
        TableBlock, TableCell, TrackedChanges,
    };

    fn make_structured_doc(
        digest_char: char,
        doc_id: &str,
        items: &[(Option<u8>, &str, u32, u32)],
    ) -> Result<Document, Box<dyn std::error::Error>> {
        let digest = digest_char.to_string().repeat(64);
        let mut blocks = Vec::with_capacity(items.len());
        let mut page_sections = std::collections::BTreeMap::new();
        for (index, &(heading_level, text, page, section_index)) in items.iter().enumerate() {
            page_sections.insert(page, section_index);
            let order = (index + 1) as u32;
            let (kind, prefix, content) = match heading_level {
                Some(level) => (
                    BlockKind::Heading,
                    "h",
                    BlockContent::Heading(HeadingBlock {
                        level,
                        text: text.to_owned(),
                        style_id: Some(format!("Heading{level}")),
                    }),
                ),
                None => (
                    BlockKind::Paragraph,
                    "p",
                    BlockContent::Paragraph(ParagraphBlock {
                        text: text.to_owned(),
                        style_id: Some("Normal".to_owned()),
                    }),
                ),
            };
            let source_path = format!("/word/document.xml::body/{prefix}[{order}]");
            blocks.push(Block {
                id: ObjectId::new(prefix, &digest, &source_path)?,
                kind,
                page: Some(page),
                bbox: Some(Rect::new(
                    72.0,
                    72.0 + index as f32 * 20.0,
                    500.0,
                    88.0 + index as f32 * 20.0,
                )?),
                z_index: 0,
                reading_order: order,
                source: SourceSpan::new(source_path),
                confidence: 1.0,
                flags: LayoutFlags::default(),
                format: Default::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content,
            });
        }
        let sections: Vec<Section> = page_sections
            .values()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|section_index| Section {
                id: ObjectId::new("sec", &digest, &format!("/body/sect[{section_index}]"))
                    .unwrap_or(ObjectId::EMPTY),
                section_index,
                page_width_pt: Some(612.0),
                page_height_pt: Some(792.0),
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
                last_block_id: None,
            })
            .collect();
        let pages = page_sections
            .into_iter()
            .map(|(number, section_index)| Page {
                number,
                width_pt: 612.0,
                height_pt: 792.0,
                rotation: 0,
                user_unit: 1.0,
                section_index: Some(section_index),
                block_ids: blocks
                    .iter()
                    .filter(|b| b.page == Some(number))
                    .map(|b| b.id)
                    .collect(),
                continued_block_ids: Vec::new(),
                overlays: Vec::new(),
            })
            .collect();
        Ok(Document {
            version: IrVersion::current(),
            id: doc_id.to_owned(),
            sha256: digest,
            format: DocumentFormat::Docx,
            size_bytes: 1,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections,
            pages,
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
        })
    }

    fn make_table_doc(
        digest_char: char,
        doc_id: &str,
        entries: &[(&str, &str, &str)],
    ) -> Result<Document, Box<dyn std::error::Error>> {
        let digest = digest_char.to_string().repeat(64);
        let mut blocks = Vec::new();
        let mut order = 0_u32;
        for (idx, &(heading, header_label, value_text)) in entries.iter().enumerate() {
            order += 1;
            let h_path = format!("/word/document.xml::body/h[{order}]");
            blocks.push(Block {
                id: ObjectId::new("h", &digest, &h_path)?,
                kind: BlockKind::Heading,
                page: Some(1),
                bbox: Some(Rect::new(
                    72.0,
                    72.0 + idx as f32 * 100.0,
                    500.0,
                    88.0 + idx as f32 * 100.0,
                )?),
                z_index: 0,
                reading_order: order,
                source: SourceSpan::new(h_path),
                confidence: 1.0,
                flags: LayoutFlags::default(),
                format: Default::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Heading(HeadingBlock {
                    level: 1,
                    text: heading.to_owned(),
                    style_id: Some("Heading1".to_owned()),
                }),
            });
            order += 1;
            let t_path = format!("/word/document.xml::body/tbl[{order}]");
            let cells = vec![
                TableCell {
                    id: ObjectId::new("cell", &digest, &format!("{t_path}/r0c0"))?,
                    row: 0,
                    column: 0,
                    row_span: 1,
                    column_span: 1,
                    bbox: None,
                    page: Some(1),
                    continuations: Vec::new(),
                    format: Default::default(),
                    text: header_label.to_owned(),
                    blocks: Vec::new(),
                    source: SourceSpan::new(format!("{t_path}/r0c0")),
                },
                TableCell {
                    id: ObjectId::new("cell", &digest, &format!("{t_path}/r1c0"))?,
                    row: 1,
                    column: 0,
                    row_span: 1,
                    column_span: 1,
                    bbox: None,
                    page: Some(1),
                    continuations: Vec::new(),
                    format: Default::default(),
                    text: value_text.to_owned(),
                    blocks: Vec::new(),
                    source: SourceSpan::new(format!("{t_path}/r1c0")),
                },
            ];
            blocks.push(Block {
                id: ObjectId::new("tbl", &digest, &t_path)?,
                kind: BlockKind::Table,
                page: Some(1),
                bbox: Some(Rect::new(
                    72.0,
                    92.0 + idx as f32 * 100.0,
                    500.0,
                    140.0 + idx as f32 * 100.0,
                )?),
                z_index: 0,
                reading_order: order,
                source: SourceSpan::new(t_path),
                confidence: 1.0,
                flags: LayoutFlags::default(),
                format: Default::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Table(TableBlock {
                    rows: 2,
                    columns: 1,
                    header_rows: 1,
                    cells,
                    column_widths_pt: Some(vec![428.0]),
                    row_heights_pt: Vec::new(),
                    cant_split_rows: Vec::new(),
                    detector: None,
                }),
            });
        }
        let block_ids = blocks.iter().map(|b| b.id).collect();
        Ok(Document {
            version: IrVersion::current(),
            id: doc_id.to_owned(),
            sha256: digest.clone(),
            format: DocumentFormat::Docx,
            size_bytes: 1,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: vec![Section {
                id: ObjectId::new("sec", &digest, "/body/sect[1]")?,
                section_index: 1,
                page_width_pt: Some(612.0),
                page_height_pt: Some(792.0),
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
                last_block_id: None,
            }],
            pages: vec![Page {
                number: 1,
                width_pt: 612.0,
                height_pt: 792.0,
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
        })
    }

    #[test]
    fn disambiguates_repeated_paragraphs_across_distinct_heading_contexts()
    -> Result<(), Box<dyn std::error::Error>> {
        let before = make_structured_doc(
            'a',
            "doc_before_ctx",
            &[
                (Some(1), "Revenue Overview", 1, 1),
                (None, "See appendix for calculation notes.", 1, 1),
                (Some(1), "Operating Expenses", 1, 1),
                (None, "See appendix for calculation notes.", 1, 1),
            ],
        )?;
        let after = make_structured_doc(
            'b',
            "doc_after_ctx",
            &[
                (Some(1), "Revenue Overview", 1, 1),
                (None, "See appendix for calculation notes.", 1, 1),
                (Some(1), "Cash Flow Summary", 1, 1),
                (None, "See appendix for calculation notes.", 1, 1),
                (Some(1), "Operating Expenses", 2, 2),
                (None, "See appendix for calculation notes.", 2, 2),
            ],
        )?;
        let outcome = diff_semantic(&before, &after)?;
        assert_eq!(outcome.semantic.lineage_ambiguous, 0);
        assert!(
            !outcome
                .warnings
                .iter()
                .any(|w| w.code == "DIFF_LINEAGE_AMBIGUOUS")
        );
        let added_paragraphs: Vec<_> = outcome
            .semantic
            .records
            .iter()
            .filter(|rec| rec.target_type == "paragraph" && rec.kind == ChangeKind::Added)
            .collect();
        assert_eq!(added_paragraphs.len(), 1);
        assert_eq!(
            added_paragraphs[0].after.as_deref(),
            Some("See appendix for calculation notes.")
        );
        Ok(())
    }

    #[test]
    fn preserves_ambiguous_lineage_when_duplicate_contexts_truly_collide()
    -> Result<(), Box<dyn std::error::Error>> {
        let before = make_structured_doc(
            'c',
            "doc_before_tie",
            &[
                (Some(1), "Revenue Overview", 1, 1),
                (None, "See appendix for calculation notes.", 1, 1),
                (None, "See appendix for calculation notes.", 1, 1),
            ],
        )?;
        let after = make_structured_doc(
            'd',
            "doc_after_tie",
            &[
                (Some(1), "Revenue Overview", 1, 1),
                (None, "See appendix for calculation notes.", 1, 1),
                (None, "See appendix for calculation notes.", 1, 1),
                (None, "See appendix for calculation notes.", 1, 1),
            ],
        )?;
        let outcome = diff_semantic(&before, &after)?;
        assert_eq!(outcome.semantic.lineage_ambiguous, 1);
        let ambiguous_records: Vec<_> = outcome
            .semantic
            .lineage
            .iter()
            .filter(|rec| rec.status == LineageStatus::Ambiguous)
            .collect();
        assert_eq!(ambiguous_records.len(), 1);
        let warning = super::lineage_ambiguity_warning(ambiguous_records[0])
            .ok_or("expected ambiguity warning")?;
        assert_eq!(warning.code, "DIFF_LINEAGE_AMBIGUOUS");
        assert!(
            outcome
                .semantic
                .records
                .iter()
                .any(|rec| rec.target_type == "paragraph" && !rec.authoritative)
        );
        Ok(())
    }

    #[test]
    fn disambiguates_modified_paragraphs_with_identical_boilerplate_neighbors_using_heading_path()
    -> Result<(), Box<dyn std::error::Error>> {
        let before = make_structured_doc(
            'e',
            "doc_before_mod",
            &[
                (Some(1), "North Region", 1, 1),
                (None, "Summary note:", 1, 1),
                (
                    None,
                    "Total target value reached 100 units this quarter.",
                    1,
                    1,
                ),
                (None, "End of note.", 1, 1),
                (Some(1), "South Region", 2, 2),
                (None, "Summary note:", 2, 2),
                (
                    None,
                    "Total target value reached 100 units this quarter.",
                    2,
                    2,
                ),
                (None, "End of note.", 2, 2),
            ],
        )?;
        let after = make_structured_doc(
            'f',
            "doc_after_mod",
            &[
                (Some(1), "South Region", 1, 2),
                (None, "Summary note:", 1, 2),
                (
                    None,
                    "Total target value reached 125 units this quarter.",
                    1,
                    2,
                ),
                (None, "End of note.", 1, 2),
                (Some(1), "North Region", 2, 1),
                (None, "Summary note:", 2, 1),
                (
                    None,
                    "Total target value reached 110 units this quarter.",
                    2,
                    1,
                ),
                (None, "End of note.", 2, 1),
            ],
        )?;
        let before_north_id = before.blocks[2].id.to_string();
        let before_south_id = before.blocks[6].id.to_string();
        let after_south_id = after.blocks[2].id.to_string();
        let after_north_id = after.blocks[6].id.to_string();
        let outcome = diff_semantic(&before, &after)?;
        assert_eq!(outcome.semantic.lineage_ambiguous, 0);
        let modified: Vec<_> = outcome
            .semantic
            .records
            .iter()
            .filter(|rec| rec.target_type == "paragraph" && rec.kind == ChangeKind::Modified)
            .collect();
        assert_eq!(modified.len(), 2);
        assert!(modified.iter().all(|rec| rec.authoritative));
        let pairs: Vec<(Option<&str>, Option<&str>)> = modified
            .iter()
            .filter_map(|rec| rec.lineage.as_ref())
            .map(|lin| (lin.before_object.as_deref(), lin.after_object.as_deref()))
            .collect();
        assert!(pairs.contains(&(
            Some(before_north_id.as_str()),
            Some(after_north_id.as_str())
        )));
        assert!(pairs.contains(&(
            Some(before_south_id.as_str()),
            Some(after_south_id.as_str())
        )));
        Ok(())
    }

    #[test]
    fn disambiguates_tables_with_identical_structure_using_table_header_signature()
    -> Result<(), Box<dyn std::error::Error>> {
        let before = make_table_doc(
            '1',
            "tbl_before",
            &[
                ("Quarter One", "Revenue USD", "1000"),
                ("Quarter Two", "Cost USD", "1000"),
            ],
        )?;
        let after = make_table_doc(
            '2',
            "tbl_after",
            &[
                ("Quarter Two", "Cost USD", "1150"),
                ("Quarter One", "Revenue USD", "1250"),
            ],
        )?;
        let before_q1_id = before.blocks[1].id.to_string();
        let before_q2_id = before.blocks[3].id.to_string();
        let after_q2_id = after.blocks[1].id.to_string();
        let after_q1_id = after.blocks[3].id.to_string();
        let outcome = diff_semantic(&before, &after)?;
        assert_eq!(outcome.semantic.lineage_ambiguous, 0);
        let modified_tables: Vec<_> = outcome
            .semantic
            .records
            .iter()
            .filter(|rec| rec.target_type == "table" && rec.kind == ChangeKind::Modified)
            .collect();
        assert_eq!(modified_tables.len(), 2);
        let pairs: Vec<(Option<&str>, Option<&str>)> = modified_tables
            .iter()
            .filter_map(|rec| rec.lineage.as_ref())
            .map(|lin| (lin.before_object.as_deref(), lin.after_object.as_deref()))
            .collect();
        assert!(pairs.contains(&(Some(before_q1_id.as_str()), Some(after_q1_id.as_str()))));
        assert!(pairs.contains(&(Some(before_q2_id.as_str()), Some(after_q2_id.as_str()))));
        Ok(())
    }
}
