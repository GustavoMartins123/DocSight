mod artifacts;
mod batch;
mod cache;
pub(crate) mod mcp;

use artifacts::validate_command_artifacts;
use cache::{CacheAction, CacheSettings, DocumentLoader, Reporting};
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::{Generator, Shell};
use docsight_agent::{
    AgentEnvelope, AgentErrorEnvelope, NdjsonWriter, ProjectionProfile, QueryLimits, WarningMode,
    apply_bounded_collection, build_single_envelope_bytes, encode_envelope, project_json,
    truncate_json_text_fields, validate_projection,
};
use docsight_core::{
    BlockContent, CoverageStatus, Diagnostic, DiagnosticSeverity, DocsightError, Document,
    DocumentFormat, DocumentSource, EvidenceRecord, ObjectId, PageFidelity, Rect, compute_coverage,
    compute_evidence, document_capabilities, write_all, write_all_group, write_directory_atomic,
};
use docsight_diff::{
    DiffDocumentIdentity, DiffOptions, DiffSummary, VisualDiff,
    diff_documents_with_passwords_and_budget,
};
use docsight_pdf::{ENGINE_NAME, PdfDocument};
use docsight_render::{
    ContactSheetRequest, HitQuery, PreparedDocument, RenderOutputMode, RenderRequest, RenderTarget,
    render_contact_sheet_with_password_and_budget, render_prepared,
    trace::{
        ArtifactLimits, ProofVerification, TraceDecisionCoverage, TraceTarget,
        create_proof_bundle_with_password_and_budget, read_proof_bundle_with_limits,
        read_trace_with_limits, record_trace_prepared, reproduction_fingerprint,
        verify_proof_bundle_with_password_and_budget, verify_trace_with_password,
    },
};
use docsight_search::{
    FindMode, FindObjectKind, FindRequest, FindResult, PageRange, PeekResult, ResolveCandidate,
    ResolveReason, ResolveResult, ResolveStatus, SemanticKind, SemanticObject, SemanticViewport,
    SpatialQueryResult, TextMatch, ViewportObject, ViewportRole, context_neighborhood,
    execute_spatial_query, execute_spatial_query_with_index, find_streaming_with_limit,
    find_summary_with_index_with_limit, find_summary_with_limit, find_with_index_and_limit,
    find_with_index_streaming_with_limit, find_with_limit, focus_object, focus_pages,
    overview as document_overview, peek_object, peek_pages, peek_section,
    resolve as resolve_descriptor,
};
use docsight_tables::{
    table_has_non_whitespace_text, table_to_json, table_to_tsv_string, write_table_csv,
    write_table_html, write_table_markdown, write_table_tsv,
};
use serde::Serialize;
use sha2::Digest;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "docsight",
    version,
    about = "Headless document inspection for agents"
)]
struct Cli {
    #[arg(
        long,
        global = true,
        help = "Use the canonical machine-readable agent contract"
    )]
    agent: bool,

    #[arg(long, global = true, help = "Run the parser in an isolated worker")]
    sandbox: bool,

    #[arg(long, global = true, help = "Emit structured diagnostics on stderr")]
    json_errors: bool,

    #[arg(long, global = true, help = "Emit one JSON object per line")]
    ndjson: bool,

    #[arg(long, global = true, help = "Hard limit for serialized output bytes")]
    max_bytes: Option<usize>,

    #[arg(
        long,
        global = true,
        value_name = "BYTES",
        value_parser = parse_byte_budget,
        help = "Override maximum document size in bytes, such as 128mb"
    )]
    max_document_bytes: Option<usize>,

    #[arg(
        long,
        global = true,
        value_name = "BYTES",
        value_parser = parse_u64_byte_budget,
        help = "Override worker memory limit in bytes, such as 1024mb"
    )]
    max_memory: Option<u64>,

    #[arg(
        long,
        global = true,
        value_name = "SECS",
        help = "Override worker CPU timeout in seconds"
    )]
    max_cpu_secs: Option<u64>,

    #[arg(
        long,
        global = true,
        value_name = "SECS",
        help = "Override worker wall-clock timeout in seconds"
    )]
    max_wall_secs: Option<u64>,

    #[arg(
        long,
        global = true,
        value_name = "BYTES",
        value_parser = parse_u64_byte_budget,
        help = "Override worker output byte limit, such as 128mb"
    )]
    max_output_bytes: Option<u64>,

    #[arg(
        long,
        global = true,
        value_name = "BYTES",
        value_parser = parse_u64_byte_budget,
        help = "Override maximum font file or embedded font stream size in bytes, such as 24mb"
    )]
    max_font_bytes: Option<u64>,

    #[arg(
        long,
        global = true,
        value_name = "COUNT",
        help = "Override maximum page count accepted during PDF parsing or DOCX layout"
    )]
    max_pages: Option<u32>,

    #[arg(
        long,
        global = true,
        value_parser = parse_byte_budget,
        help = "Adaptive serialized-output byte budget, such as 4kb or 24kb"
    )]
    budget: Option<usize>,

    #[arg(
        long,
        global = true,
        value_enum,
        help = "Fixed compact, balanced or rich evidence projection"
    )]
    budget_profile: Option<BudgetProfile>,

    #[arg(long, global = true, help = "Maximum number of result items")]
    max_items: Option<usize>,

    #[arg(long, global = true, help = "Maximum characters in text fields")]
    text_limit: Option<usize>,

    #[arg(
        long = "continue",
        global = true,
        help = "Resume from a continuation token"
    )]
    continue_token: Option<String>,

    #[arg(
        long,
        global = true,
        value_enum,
        default_value_t = WarningModeArg::Full,
        help = "Diagnostic warning verbosity: full, summary or codes"
    )]
    warning_mode: WarningModeArg,

    #[arg(
        long,
        global = true,
        value_delimiter = ',',
        help = "Project selected result fields"
    )]
    select: Option<Vec<String>>,

    #[arg(short, long, global = true)]
    quiet: bool,

    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "Read the PDF password from a bounded single-line file"
    )]
    password_file: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "Read the before-document PDF password from a bounded single-line file"
    )]
    password_before_file: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "Read the after-document PDF password from a bounded single-line file"
    )]
    password_after_file: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "Reuse parsed document IR from an opt-in content-addressed cache directory"
    )]
    cache_dir: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        value_name = "BYTES",
        value_parser = parse_byte_budget,
        help = "Maximum total cache entry bytes, such as 64mb (default 256mb)"
    )]
    cache_max_bytes: Option<usize>,

    #[arg(
        long,
        global = true,
        value_name = "COUNT",
        help = "Maximum number of cache entries (default 4096)"
    )]
    cache_max_entries: Option<u64>,

    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "Load additional OpenType fonts deterministically from a directory"
    )]
    font_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

impl Cli {
    fn max_document_bytes(&self) -> u64 {
        self.max_document_bytes
            .map(|b| b as u64)
            .unwrap_or(docsight_core::MAX_INSPECT_BYTES)
    }

    fn resource_budget(&self) -> Result<docsight_core::ResourceBudget, DocsightError> {
        let mut budget = docsight_core::ResourceBudget::from_env()?.unwrap_or_default();
        if let Some(bytes) = self.max_document_bytes {
            budget.max_document_bytes = bytes as u64;
        }
        if let Some(bytes) = self.max_memory {
            budget.max_memory_bytes = bytes;
        }
        if let Some(secs) = self.max_cpu_secs {
            budget.max_cpu_secs = secs;
        }
        if let Some(secs) = self.max_wall_secs {
            budget.max_wall_secs = secs;
        }
        if let Some(bytes) = self.max_output_bytes {
            budget.max_output_bytes = bytes;
        }
        if let Some(bytes) = self.max_font_bytes {
            budget.max_font_bytes = bytes;
        }
        if let Some(pages) = self.max_pages {
            budget.max_pages = pages;
        }
        budget.validate()?;
        Ok(budget)
    }

    fn has_resource_budget_flags(&self) -> bool {
        self.max_document_bytes.is_some()
            || self.max_memory.is_some()
            || self.max_cpu_secs.is_some()
            || self.max_wall_secs.is_some()
            || self.max_output_bytes.is_some()
            || self.max_font_bytes.is_some()
            || self.max_pages.is_some()
    }

    fn query_limits(&self) -> QueryLimits {
        QueryLimits {
            max_bytes: self.max_bytes,
            max_items: self.max_items,
            text_limit: self.text_limit,
            continue_token: self.continue_token.clone(),
            select: self.select.clone(),
            budget_bytes: self.budget,
            budget_profile: self.budget_profile.map(Into::into),
            warning_mode: self.warning_mode.into(),
        }
    }

    fn is_agent_json(&self, subcommand_json: bool) -> bool {
        self.agent
            || subcommand_json
            || self.max_bytes.is_some()
            || self.max_items.is_some()
            || self.text_limit.is_some()
            || self.continue_token.is_some()
            || self.select.is_some()
            || self.budget.is_some()
            || self.budget_profile.is_some()
    }

    fn quiet_mode(&self) -> bool {
        self.quiet || self.agent
    }

    fn structured_errors(&self) -> bool {
        self.json_errors || self.agent || self.ndjson
    }

    fn agent_error_envelope(&self) -> bool {
        self.agent || self.ndjson
    }

    fn reporting(&self) -> Reporting {
        Reporting {
            quiet: self.quiet_mode(),
            json_errors: self.structured_errors(),
        }
    }

    fn cache_settings(&self) -> Option<CacheSettings> {
        self.cache_dir.as_deref().map(|directory| {
            CacheSettings::new(directory, self.cache_max_bytes, self.cache_max_entries)
        })
    }

    fn has_machine_output_limits(&self) -> bool {
        self.max_bytes.is_some()
            || self.max_items.is_some()
            || self.text_limit.is_some()
            || self.continue_token.is_some()
            || self.select.is_some()
            || self.budget.is_some()
            || self.budget_profile.is_some()
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(about = SUMMARY_CAPABILITIES)]
    Capabilities {
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_COMPLETIONS)]
    Completions { shell: Shell },
    #[command(about = SUMMARY_INSPECT)]
    Inspect {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_OUTLINE)]
    Outline {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_TEXT)]
    Text {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_TABLES)]
    Tables {
        path: PathBuf,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        semantic_only: bool,
    },
    #[command(about = SUMMARY_TABLE)]
    Table {
        path: PathBuf,
        object: String,
        #[arg(long, value_enum, default_value_t = TableFormat::Markdown)]
        format: TableFormat,
        #[arg(long)]
        semantic_only: bool,
    },
    #[command(about = SUMMARY_PAGE)]
    Page {
        path: PathBuf,
        page: u32,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_RENDER)]
    Render {
        path: PathBuf,
        #[arg(long)]
        page: u32,
        #[arg(long, default_value_t = 144)]
        dpi: u16,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        trace: Option<PathBuf>,
    },
    #[command(about = SUMMARY_CONTACT_SHEET)]
    ContactSheet {
        path: PathBuf,
        #[arg(long, value_name = "PAGES")]
        pages: String,
        #[arg(long, default_value_t = docsight_render::CONTACT_SHEET_DEFAULT_DPI)]
        dpi: u16,
        #[arg(long)]
        out: PathBuf,
    },
    #[command(about = SUMMARY_CROP)]
    Crop {
        path: PathBuf,
        #[arg(long)]
        page: Option<u32>,
        #[arg(long, value_parser = parse_bbox)]
        bbox: Option<Rect>,
        #[arg(long)]
        object: Option<String>,
        #[arg(long, default_value_t = 144)]
        dpi: u16,
        #[arg(long)]
        out: PathBuf,
    },
    #[command(about = SUMMARY_IMAGES)]
    Images {
        path: PathBuf,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        semantic_only: bool,
    },
    #[command(about = SUMMARY_LINKS)]
    Links {
        path: PathBuf,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        semantic_only: bool,
    },
    #[command(about = SUMMARY_DIFF)]
    Diff {
        before: PathBuf,
        after: PathBuf,
        #[arg(long)]
        summary: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        visual: bool,
        #[arg(long, default_value_t = 144)]
        dpi: u16,
        #[arg(long, default_value_t = 8)]
        threshold: u8,
        #[arg(long)]
        out_dir: Option<PathBuf>,
    },
    #[command(about = SUMMARY_FINGERPRINT)]
    Fingerprint {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_EVIDENCE)]
    Evidence {
        path: PathBuf,
        object: String,
        #[arg(long, default_value_t = DEFAULT_EVIDENCE_RENDER_DPI)]
        render_dpi: u16,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_BUNDLE)]
    Bundle {
        path: PathBuf,
        #[arg(long)]
        page: Option<u32>,
        #[arg(long, value_parser = parse_bbox)]
        bbox: Option<Rect>,
        #[arg(long)]
        object: Option<String>,
        #[arg(long, default_value_t = 144)]
        dpi: u16,
        #[arg(long)]
        include_crop: bool,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_REPLAY)]
    Replay {
        trace: PathBuf,
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_VERIFY)]
    Verify {
        bundle: PathBuf,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_COVERAGE)]
    Coverage {
        path: PathBuf,
        #[arg(long)]
        page: Option<u32>,
        #[arg(long)]
        regions: bool,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_HIT)]
    Hit {
        path: PathBuf,
        #[arg(long)]
        page: u32,
        #[arg(long)]
        point: Option<String>,
        #[arg(long)]
        bbox: Option<String>,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_QUERY)]
    Query {
        path: PathBuf,
        expression: String,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_FIND)]
    Find {
        path: PathBuf,
        pattern: String,
        #[arg(long)]
        regex: bool,
        #[arg(long)]
        ignore_case: bool,
        #[arg(long, value_enum, value_delimiter = ',')]
        kind: Vec<FindKindArg>,
        #[arg(long, value_parser = parse_page_range)]
        pages: Option<PageRange>,
        #[arg(long, value_parser = parse_bbox)]
        bbox: Option<Rect>,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_OVERVIEW)]
    Overview {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_FOCUS)]
    Focus {
        path: PathBuf,
        target: Option<String>,
        #[arg(long, value_parser = parse_page_range)]
        pages: Option<PageRange>,
        #[arg(long)]
        related: bool,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_PEEK)]
    Peek {
        path: PathBuf,
        #[arg(long)]
        page: Option<u32>,
        #[arg(long, value_parser = parse_page_range)]
        pages: Option<PageRange>,
        #[arg(long)]
        object: Option<String>,
        #[arg(long)]
        section: Option<u32>,
        #[arg(long)]
        related: bool,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_CONTEXT)]
    Context {
        path: PathBuf,
        object: Option<String>,
        #[arg(long)]
        find: Option<String>,
        #[arg(long, value_enum)]
        kind: Option<InteractionKind>,
        #[arg(
            long,
            value_enum,
            value_delimiter = ',',
            default_value = "content,neighbors,geometry,fidelity,provenance,heading,related"
        )]
        include: Vec<ContextInclude>,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_CACHE)]
    Cache {
        #[command(subcommand)]
        action: CacheCommand,
    },
    #[command(about = SUMMARY_RESOLVE)]
    Resolve {
        path: PathBuf,
        #[arg(long)]
        text: String,
        #[arg(long, value_enum)]
        kind: Option<InteractionKind>,
        #[arg(long, value_parser = parse_page_range)]
        pages: Option<PageRange>,
        #[arg(long)]
        json: bool,
    },
    #[command(about = SUMMARY_BATCH)]
    Batch,
    #[command(about = SUMMARY_MCP)]
    Mcp {
        #[arg(long, help = "Path to the mandatory docsight.mcp-policy/v1 policy")]
        policy: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum CacheCommand {
    #[command(about = "report entry, quarantine and temporary file counts")]
    Stats {
        #[arg(long)]
        json: bool,
    },
    #[command(about = "validate every entry and quarantine invalid ones")]
    Verify {
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "remove quarantine, stale temporaries and entries from other engines, then enforce limits"
    )]
    Prune {
        #[arg(long)]
        json: bool,
    },
    #[command(about = "remove every entry, quarantined file and temporary file")]
    Clear {
        #[arg(long)]
        json: bool,
    },
}

impl CacheCommand {
    fn action(&self) -> (CacheAction, bool) {
        match self {
            Self::Stats { json } => (CacheAction::Stats, *json),
            Self::Verify { json } => (CacheAction::Verify, *json),
            Self::Prune { json } => (CacheAction::Prune, *json),
            Self::Clear { json } => (CacheAction::Clear, *json),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
enum TableFormat {
    Json,
    Markdown,
    Csv,
    Html,
    Tsv,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum)]
pub(crate) enum WarningModeArg {
    #[default]
    Full,
    Summary,
    Codes,
}

impl From<WarningModeArg> for WarningMode {
    fn from(value: WarningModeArg) -> Self {
        match value {
            WarningModeArg::Full => Self::Full,
            WarningModeArg::Summary => Self::Summary,
            WarningModeArg::Codes => Self::Codes,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
enum BudgetProfile {
    Compact,
    Balanced,
    Rich,
}

impl From<BudgetProfile> for ProjectionProfile {
    fn from(value: BudgetProfile) -> Self {
        match value {
            BudgetProfile::Compact => Self::Compact,
            BudgetProfile::Balanced => Self::Balanced,
            BudgetProfile::Rich => Self::Rich,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContextInclude {
    Content,
    Neighbors,
    Geometry,
    Fidelity,
    Provenance,
    Heading,
    Related,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
enum FindKindArg {
    Paragraph,
    Heading,
    ListItem,
    Table,
    Figure,
    Shape,
    Note,
    Unknown,
    TableCell,
    Header,
    Footer,
    Watermark,
    CommentMarker,
    Annotation,
    Hyperlink,
}

impl FindKindArg {
    fn to_find_kind(self) -> FindObjectKind {
        match self {
            Self::Paragraph => FindObjectKind::Paragraph,
            Self::Heading => FindObjectKind::Heading,
            Self::ListItem => FindObjectKind::ListItem,
            Self::Table => FindObjectKind::Table,
            Self::Figure => FindObjectKind::Figure,
            Self::Shape => FindObjectKind::Shape,
            Self::Note => FindObjectKind::Note,
            Self::Unknown => FindObjectKind::Unknown,
            Self::TableCell => FindObjectKind::TableCell,
            Self::Header => FindObjectKind::Header,
            Self::Footer => FindObjectKind::Footer,
            Self::Watermark => FindObjectKind::Watermark,
            Self::CommentMarker => FindObjectKind::CommentMarker,
            Self::Annotation => FindObjectKind::Annotation,
            Self::Hyperlink => FindObjectKind::Hyperlink,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
enum InteractionKind {
    Paragraph,
    Heading,
    ListItem,
    Table,
    Figure,
    Shape,
    Note,
    Unknown,
    Header,
    Footer,
    Watermark,
    CommentMarker,
    Annotation,
}

impl From<InteractionKind> for SemanticKind {
    fn from(value: InteractionKind) -> Self {
        match value {
            InteractionKind::Paragraph => Self::Paragraph,
            InteractionKind::Heading => Self::Heading,
            InteractionKind::ListItem => Self::ListItem,
            InteractionKind::Table => Self::Table,
            InteractionKind::Figure => Self::Figure,
            InteractionKind::Shape => Self::Shape,
            InteractionKind::Note => Self::Note,
            InteractionKind::Unknown => Self::Unknown,
            InteractionKind::Header => Self::Header,
            InteractionKind::Footer => Self::Footer,
            InteractionKind::Watermark => Self::Watermark,
            InteractionKind::CommentMarker => Self::CommentMarker,
            InteractionKind::Annotation => Self::Annotation,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
struct InspectCapabilities {
    structure: bool,
    text: bool,
    render: bool,
}

#[derive(Clone, Debug, Serialize)]
struct CapabilityAssessment {
    available: bool,
    source_faithful: bool,
    fidelity: &'static str,
}

impl CapabilityAssessment {
    fn from_status(status: CoverageStatus) -> Self {
        Self {
            available: status != CoverageStatus::Unsupported,
            source_faithful: status == CoverageStatus::Exact,
            fidelity: status.as_str(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
struct InspectCapabilityDetails {
    structure: CapabilityAssessment,
    text: CapabilityAssessment,
    render: CapabilityAssessment,
}

impl InspectCapabilityDetails {
    fn from_document(document: &Document) -> Self {
        let capabilities = document_capabilities(document);
        Self {
            structure: CapabilityAssessment::from_status(capabilities.structure),
            text: CapabilityAssessment::from_status(capabilities.text),
            render: CapabilityAssessment::from_status(capabilities.render),
        }
    }

    fn available(&self) -> InspectCapabilities {
        InspectCapabilities {
            structure: self.structure.available,
            text: self.text.available,
            render: self.render.available,
        }
    }

    fn source_faithful(&self) -> InspectCapabilities {
        InspectCapabilities {
            structure: self.structure.source_faithful,
            text: self.text.source_faithful,
            render: self.render.source_faithful,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct InspectResult {
    pub(crate) format: DocumentFormat,
    pub(crate) size_bytes: u64,
    pub(crate) capabilities: InspectCapabilities,
    pub(crate) source_faithful: InspectCapabilities,
    pub(crate) capability_details: InspectCapabilityDetails,
    pub(crate) blocks_by_kind: BTreeMap<&'static str, usize>,
    pub(crate) paragraphs: Option<usize>,
    pub(crate) headings: Option<usize>,
    pub(crate) tables: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) figures: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) comments: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tracked: Option<docsight_core::TrackedChanges>,
    pub(crate) pages: Option<u32>,
    pub(crate) engine: Option<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct HeadingRecord {
    pub(crate) id: ObjectId,
    pub(crate) level: u8,
    pub(crate) text: String,
    pub(crate) source: String,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct OutlineResult {
    pub(crate) headings: Vec<HeadingRecord>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct TextRecord {
    pub(crate) id: String,
    pub(crate) kind: &'static str,
    pub(crate) text: String,
}

#[derive(Clone, Debug, Serialize)]
struct TextResult {
    blocks: Vec<TextRecord>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct TableSummary {
    pub(crate) id: String,
    pub(crate) page: Option<u32>,
    pub(crate) rows: u32,
    pub(crate) columns: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) confidence: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detector: Option<String>,
    pub(crate) review: bool,
    pub(crate) source: String,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct TablesResult {
    pub(crate) tables: Vec<TableSummary>,
    pub(crate) page_fidelity: PageFidelity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) geometry_status: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct PageSpanRecord {
    pub(crate) id: ObjectId,
    pub(crate) text: String,
    pub(crate) bbox: Rect,
    pub(crate) reading_order: u32,
    pub(crate) confidence: f32,
    pub(crate) source: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) continued: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct PageOverlayRecord {
    pub(crate) id: ObjectId,
    pub(crate) kind: docsight_core::OverlayKind,
    pub(crate) text: String,
    pub(crate) bbox: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct PageResult {
    pub(crate) number: u32,
    pub(crate) width_pt: f32,
    pub(crate) height_pt: f32,
    pub(crate) spans: Vec<PageSpanRecord>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) overlays: Vec<PageOverlayRecord>,
    pub(crate) page_fidelity: PageFidelity,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ImageRecord {
    pub(crate) id: ObjectId,
    pub(crate) alt_text: Option<String>,
    pub(crate) caption: Option<String>,
    pub(crate) width_pt: Option<f32>,
    pub(crate) height_pt: Option<f32>,
    pub(crate) page: Option<u32>,
    pub(crate) resource: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct ImagesResult {
    images: Vec<ImageRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    geometry_status: Option<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct LinkRecord {
    pub(crate) id: ObjectId,
    pub(crate) text: String,
    pub(crate) target: String,
    pub(crate) is_external: bool,
    pub(crate) page: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
struct LinksResult {
    links: Vec<LinkRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    geometry_status: Option<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
struct CommandCapability {
    name: &'static str,
    summary: &'static str,
    invocation: &'static str,
    formats: &'static [&'static str],
    ndjson: bool,
    ndjson_events: &'static [&'static str],
    bounded: bool,
    result_schema: Option<&'static str>,
    result_root: Option<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
struct AgentSandboxCapability {
    flag: &'static str,
    agent_default: bool,
    recommended_for_untrusted_input: bool,
    supported_platforms: &'static [&'static str],
    enforced_controls: &'static [&'static str],
    unsupported_platform_behavior: &'static str,
    failure_mode: &'static str,
}

#[derive(Clone, Debug, Serialize)]
struct AgentPdfPasswordCapability {
    flag: &'static str,
    diff_flags: &'static [&'static str],
    applies_to: &'static [&'static str],
    transport: &'static str,
    file_format: &'static str,
    maximum_password_bytes: usize,
    supported_algorithms: &'static [&'static str],
    limitations: &'static [&'static str],
    encrypted_document_exit_code: u8,
    secret_in_argv: bool,
    secret_persisted: bool,
    failure_mode: &'static str,
}

#[derive(Clone, Debug, Serialize)]
struct AgentCacheCapability {
    flag: &'static str,
    limit_flags: &'static [&'static str],
    agent_default: bool,
    artifact: &'static str,
    layout: &'static str,
    applies_to_commands: &'static [&'static str],
    maintenance_command: &'static str,
    maintenance_actions: &'static [&'static str],
    key_components: &'static [&'static str],
    default_max_bytes: u64,
    default_max_entries: u64,
    write_mode: &'static str,
    invalid_entry_behavior: &'static str,
    sandbox_behavior: &'static str,
    password_file_behavior: &'static str,
    output_identity: &'static str,
    failure_mode: &'static str,
}

#[derive(Clone, Debug, Serialize)]
struct AgentErrorContract {
    channel: &'static str,
    schema: &'static str,
    success_exit_code: u8,
    codes: &'static [docsight_core::ErrorCatalogEntry],
}

#[derive(Clone, Debug, Serialize)]
struct AgentCapabilitiesResult {
    profile: &'static str,
    protocol: &'static str,
    projection_schema: &'static str,
    error_schema: &'static str,
    error_channel: &'static str,
    errors: AgentErrorContract,
    invocation_prefix: &'static str,
    sandbox: AgentSandboxCapability,
    pdf_password: AgentPdfPasswordCapability,
    cache: AgentCacheCapability,
    document_formats: &'static [&'static str],
    output_modes: &'static [&'static str],
    agent_defaults: &'static str,
    limits: &'static [&'static str],
    ingestion_limits: &'static [docsight_ingest::IngestionLimit],
    coordinate_system: &'static str,
    commands: Vec<CommandCapability>,
}

#[derive(Clone, Debug, Serialize)]
struct CapabilitiesEnvelope {
    schema: &'static str,
    engine: &'static str,
    result: AgentCapabilitiesResult,
}

#[derive(Clone, Debug, Serialize)]
struct QueryNdjsonSummary {
    query: String,
    total_matches: usize,
    geometry_unavailable_objects: usize,
}

#[derive(Clone, Debug, Serialize)]
struct OverviewNdjsonSummary {
    format: DocumentFormat,
    page_count: usize,
    counts: docsight_search::OverviewCounts,
    total_landmarks: usize,
}

#[derive(Clone, Debug, Serialize)]
struct FocusNdjsonSummary {
    target: docsight_search::ViewportTarget,
    scope_pages: Vec<u32>,
    total_objects: usize,
}

#[derive(Clone, Debug, Serialize)]
struct PeekNdjsonSummary {
    target: docsight_search::PeekTarget,
    scope_pages: Vec<u32>,
    total_objects: usize,
}

#[derive(Clone, Debug, Serialize)]
struct ResolveNdjsonSummary {
    query: docsight_search::ResolveQuery,
    status: ResolveStatus,
    total_candidates: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContextSelectionMode {
    ExplicitObject,
    Find,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ContextSelection {
    pub(crate) mode: ContextSelectionMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) descriptor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chosen_object: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) matched_range: Option<TextMatch>,
    pub(crate) reasons: Vec<ResolveReason>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ContextPage {
    pub(crate) number: u32,
    pub(crate) width_pt: f32,
    pub(crate) height_pt: f32,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ContextSection {
    pub(crate) id: ObjectId,
    pub(crate) index: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContextSectionStatus {
    Exact,
    NotApplicable,
    Unavailable,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ContextContainers {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) page: Option<ContextPage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) section: Option<ContextSection>,
    pub(crate) section_status: ContextSectionStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) section_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) object: Option<ContextContainerObject>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ContextContainerObject {
    pub(crate) id: ObjectId,
    pub(crate) kind: docsight_core::BlockKind,
}

fn context_content(
    object: &docsight_core::DocumentObject<'_>,
) -> Result<serde_json::Value, DocsightError> {
    use docsight_core::DocumentObject;
    match object {
        DocumentObject::Block { block, .. } => {
            serde_json::to_value(&block.content).map_err(output_serialization_error)
        }
        DocumentObject::TableCell { cell, .. } => Ok(serde_json::json!({
            "type": "table_cell",
            "row": cell.row,
            "column": cell.column,
            "row_span": cell.row_span,
            "column_span": cell.column_span,
            "text": cell.text,
            "blocks": cell.blocks,
        })),
        DocumentObject::Overlay(overlay) => Ok(serde_json::json!({
            "type": "overlay",
            "kind": overlay.kind,
            "text": overlay.text
        })),
        DocumentObject::Hyperlink(link) => Ok(serde_json::json!({
            "type": "hyperlink",
            "target": link.target,
            "is_external": link.is_external,
            "text": link.text,
        })),
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ContextRelatedObject {
    pub(crate) role: ViewportRole,
    pub(crate) confidence: f32,
    pub(crate) provenance: String,
    pub(crate) object: SemanticObject,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ContextGeometry {
    pub(crate) available: bool,
    pub(crate) coordinate_system: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) page: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bbox: Option<Rect>,
    pub(crate) z_index: i32,
    pub(crate) reading_order: u32,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ContextFidelity {
    pub(crate) available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) text: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) structure: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) geometry: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) visual: Option<f32>,
    pub(crate) reasons: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ContextProvenance {
    pub(crate) source_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source_offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source_length: Option<u64>,
    pub(crate) confidence: f32,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ContextPackage {
    pub(crate) target: SemanticObject,
    pub(crate) containers: ContextContainers,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) heading: Option<ContextRelatedObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) neighbors: Option<Vec<ContextRelatedObject>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) related: Option<Vec<ContextRelatedObject>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) content: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) geometry: Option<ContextGeometry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fidelity: Option<ContextFidelity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) provenance: Option<ContextProvenance>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ContextResult {
    pub(crate) status: ResolveStatus,
    pub(crate) selection: ContextSelection,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) context: Option<ContextPackage>,
    pub(crate) total_candidates: usize,
    pub(crate) candidates: Vec<ResolveCandidate>,
}

const DEFAULT_EVIDENCE_RENDER_DPI: u16 = 144;
const MAX_PDF_PASSWORD_BYTES: usize = 127;

pub(crate) struct PdfPassword(Vec<u8>);

impl PdfPassword {
    fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for PdfPassword {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

fn read_pdf_password(path: &Path) -> Result<PdfPassword, DocsightError> {
    let file = std::fs::File::open(path).map_err(|source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let metadata = file.metadata().map_err(|source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(DocsightError::InvalidArgument {
            message: "PDF password path must identify a regular file".to_owned(),
        });
    }
    let maximum_file_bytes =
        u64::try_from(MAX_PDF_PASSWORD_BYTES + 2).map_err(|_| DocsightError::ResourceLimit {
            resource: "PDF password file bytes".to_owned(),
            limit: u64::MAX,
        })?;
    if metadata.len() > maximum_file_bytes {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF password file bytes".to_owned(),
            limit: maximum_file_bytes,
        });
    }
    let mut password = PdfPassword(Vec::with_capacity(MAX_PDF_PASSWORD_BYTES + 2));
    file.take(maximum_file_bytes + 1)
        .read_to_end(&mut password.0)
        .map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if password.0.len() > MAX_PDF_PASSWORD_BYTES + 2 {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF password file bytes".to_owned(),
            limit: maximum_file_bytes,
        });
    }
    if password.0.last() == Some(&b'\n') {
        password.0.pop();
        if password.0.last() == Some(&b'\r') {
            password.0.pop();
        }
    }
    if password.0.is_empty() {
        return Err(DocsightError::InvalidArgument {
            message: "PDF password file must contain a non-empty password".to_owned(),
        });
    }
    if password.0.contains(&b'\n') || password.0.contains(&b'\r') {
        return Err(DocsightError::InvalidArgument {
            message: "PDF password file must contain exactly one line".to_owned(),
        });
    }
    if password.0.len() > MAX_PDF_PASSWORD_BYTES {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF password bytes".to_owned(),
            limit: MAX_PDF_PASSWORD_BYTES as u64,
        });
    }
    Ok(password)
}

fn print_build_identity() -> Result<(), DocsightError> {
    let executable_sha256 = cache::running_executable_sha256()?;
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(
        writer,
        "docsight {} schema={} target={} executable_sha256={}",
        env!("CARGO_PKG_VERSION"),
        docsight_agent::AGENT_SCHEMA,
        env!("DOCSIGHT_BUILD_TARGET"),
        executable_sha256
    )
    .map_err(stdout_error)
}

fn main() -> ExitCode {
    let mut version_arguments = std::env::args_os();
    let _program = version_arguments.next();
    let version_request = version_arguments.next().as_deref()
        == Some(std::ffi::OsStr::new("--version"))
        && version_arguments.next().is_none();
    if version_request {
        return match print_build_identity() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                if emit_error(&error, false, false).is_err() {
                    return ExitCode::from(40);
                }
                ExitCode::from(error.exit_code())
            }
        };
    }
    let agent_env = std::env::var("DOCSIGHT_AGENT")
        .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    let agent_mode = agent_env || std::env::args().any(|argument| argument == "--agent");
    let ndjson_mode = std::env::args().any(|argument| argument == "--ndjson");
    let machine_error_mode = agent_mode || ndjson_mode;
    let sandbox_json_errors =
        machine_error_mode || std::env::args().any(|argument| argument == "--json-errors");
    if let Err(error) = docsight_worker::apply_sandbox_limits_if_child() {
        let exit_code = error.exit_code();
        return if emit_error(&error, sandbox_json_errors, machine_error_mode).is_ok() {
            ExitCode::from(exit_code)
        } else {
            ExitCode::from(40)
        };
    }
    let mut cli = match parse_cli() {
        Ok(Ok(cli)) => cli,
        Ok(Err(error)) if machine_error_mode => {
            let docsight_error = DocsightError::InvalidArgument {
                message: error.to_string(),
            };
            let exit_code = docsight_error.exit_code();
            if emit_error(&docsight_error, true, true).is_err() {
                return ExitCode::from(40);
            }
            return ExitCode::from(exit_code);
        }
        Ok(Err(error)) => error.exit(),
        Err(error) => {
            let exit_code = error.exit_code();
            if emit_error(&error, sandbox_json_errors, machine_error_mode).is_err() {
                return ExitCode::from(40);
            }
            return ExitCode::from(exit_code);
        }
    };
    if agent_env && !cli.agent {
        cli.agent = true;
    }
    if let Some(font_dir) = &cli.font_dir
        && let Err(error) = docsight_layout::set_font_dir_override(font_dir)
    {
        let exit_code = error.exit_code();
        return if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope()).is_ok() {
            ExitCode::from(exit_code)
        } else {
            ExitCode::from(40)
        };
    }
    if !matches!(cli.command, Command::Mcp { .. })
        && let Err(error) = cli.resource_budget()
    {
        let exit_code = error.exit_code();
        return if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope()).is_ok() {
            ExitCode::from(exit_code)
        } else {
            ExitCode::from(40)
        };
    }
    if std::env::var_os(docsight_core::SANDBOX_ARTIFACT_STAGE_ENV).is_none()
        && let Err(error) = validate_command_artifacts(&cli.command)
    {
        let exit_code = error.exit_code();
        return if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope()).is_ok() {
            ExitCode::from(exit_code)
        } else {
            ExitCode::from(40)
        };
    }
    if cli.sandbox && matches!(cli.command, Command::Mcp { .. }) {
        let error = DocsightError::InvalidArgument {
            message: "MCP always isolates each call; use --policy instead of --sandbox".to_owned(),
        };
        return if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope()).is_ok() {
            ExitCode::from(2)
        } else {
            ExitCode::from(40)
        };
    }
    if cli.sandbox && matches!(cli.command, Command::Batch) {
        return batch::run_sandboxed(&cli);
    }
    if cli.sandbox {
        return run_sandboxed(&cli);
    }
    match execute(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let exit_code = error.exit_code();
            if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope()).is_err() {
                return ExitCode::from(40);
            }
            ExitCode::from(exit_code)
        }
    }
}

#[inline(never)]
fn parse_cli() -> Result<Result<Box<Cli>, clap::Error>, DocsightError> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let handle = std::thread::Builder::new()
        .name("docsight-cli-parse".to_owned())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || Cli::try_parse_from(args).map(Box::new))
        .map_err(|error| DocsightError::BackendFailure {
            backend: "docsight-cli".to_owned(),
            message: format!("failed to spawn CLI parser thread: {error}"),
        })?;
    handle.join().map_err(|_| DocsightError::BackendFailure {
        backend: "docsight-cli".to_owned(),
        message: "CLI parser thread panicked".to_owned(),
    })
}

#[inline(never)]
fn append_font_dir_read_grant(
    cli: &Cli,
    environment: &mut Vec<(String, String)>,
) -> Result<(), DocsightError> {
    let env_font_dir = std::env::var_os(docsight_layout::FONT_DIR_ENV).map(PathBuf::from);
    let selected = cli.font_dir.as_ref().or(env_font_dir.as_ref());
    if let Some(font_dir) = selected {
        let font_dir_text = font_dir
            .to_str()
            .ok_or_else(|| DocsightError::InvalidArgument {
                message: format!(
                    "font directory path is not valid UTF-8: {}",
                    font_dir.display()
                ),
            })?;
        if cli.font_dir.is_none() {
            environment.push((
                docsight_layout::FONT_DIR_ENV.to_owned(),
                font_dir_text.to_owned(),
            ));
        }
        if font_dir.is_dir() {
            let grants = serde_json::to_string(&[font_dir_text]).map_err(|error| {
                DocsightError::BackendFailure {
                    backend: "docsight-cli".to_owned(),
                    message: error.to_string(),
                }
            })?;
            environment.push((docsight_worker::SANDBOX_READ_PATHS_ENV.to_owned(), grants));
        }
    }
    Ok(())
}

#[inline(never)]
fn run_sandboxed(cli: &Cli) -> ExitCode {
    if let Err(error) = validate_cache_arguments(cli) {
        let exit_code = error.exit_code();
        return if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope()).is_ok() {
            ExitCode::from(exit_code)
        } else {
            ExitCode::from(40)
        };
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            let error = DocsightError::Io {
                path: std::env::args()
                    .next()
                    .map(PathBuf::from)
                    .unwrap_or_default(),
                source: error,
            };
            let exit_code = error.exit_code();
            return if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope())
                .is_ok()
            {
                ExitCode::from(exit_code)
            } else {
                ExitCode::from(40)
            };
        }
    };
    let handoff = match (cli.cache_settings(), cached_document_path(&cli.command)) {
        (Some(settings), Some(document)) => cache::SandboxCacheHandoff::prepare(
            &settings,
            document,
            &exe,
            cli.reporting(),
            cli.max_document_bytes(),
        ),
        _ => Ok(None),
    };
    let environment = handoff.and_then(|handoff| {
        let mut environment = vec![(
            docsight_worker::SANDBOX_CHILD_ENV.to_owned(),
            "1".to_owned(),
        )];
        if let Some(handoff) = &handoff {
            environment.extend(handoff.environment()?);
        }
        Ok((handoff, environment))
    });
    let (handoff, mut environment) = match environment {
        Ok(prepared) => prepared,
        Err(error) => {
            let exit_code = error.exit_code();
            return if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope())
                .is_ok()
            {
                ExitCode::from(exit_code)
            } else {
                ExitCode::from(40)
            };
        }
    };
    let artifact_handoff = match prepare_artifact_handoff(&cli.command) {
        Ok(handoff) => handoff,
        Err(error) => {
            let exit_code = error.exit_code();
            return if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope())
                .is_ok()
            {
                ExitCode::from(exit_code)
            } else {
                ExitCode::from(40)
            };
        }
    };
    if let Some(handoff) = &artifact_handoff {
        environment.extend(handoff.environment.iter().cloned());
    }
    if let Err(error) = append_font_dir_read_grant(cli, &mut environment) {
        let exit_code = error.exit_code();
        return if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope()).is_ok() {
            ExitCode::from(exit_code)
        } else {
            ExitCode::from(40)
        };
    }
    let raw_args = cache::strip_cache_arguments(
        std::env::args()
            .skip(1)
            .filter(|arg| arg != "--sandbox")
            .collect(),
    );
    let budget = match cli.resource_budget() {
        Ok(budget) => budget,
        Err(error) => {
            let exit_code = error.exit_code();
            return if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope())
                .is_ok()
            {
                ExitCode::from(exit_code)
            } else {
                ExitCode::from(40)
            };
        }
    };
    let sandbox_policy = docsight_worker::SandboxPolicy::from_budget(&budget);
    let budget_json = match serde_json::to_string(&budget) {
        Ok(json) => json,
        Err(error) => {
            let error = DocsightError::BackendFailure {
                backend: "docsight-cli".to_owned(),
                message: error.to_string(),
            };
            let exit_code = error.exit_code();
            return if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope())
                .is_ok()
            {
                ExitCode::from(exit_code)
            } else {
                ExitCode::from(40)
            };
        }
    };
    environment.push((docsight_core::RESOURCE_BUDGET_ENV.to_owned(), budget_json));
    if cli.ndjson && artifact_handoff.is_none() {
        match docsight_worker::run_in_sandbox_streaming_with_env(
            Some(&exe),
            &sandbox_policy,
            &raw_args,
            &environment,
            io::stdout(),
            io::stderr(),
        ) {
            Ok(output) => {
                if output.exit_code == 0
                    && let Some(handoff) = handoff
                    && let Err(error) = handoff.commit(cli.reporting())
                {
                    let exit_code = error.exit_code();
                    if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope())
                        .is_err()
                    {
                        return ExitCode::from(40);
                    }
                    return ExitCode::from(exit_code);
                }
                return ExitCode::from(output.exit_code);
            }
            Err(error) => {
                let exit_code = error.exit_code();
                if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope()).is_err()
                {
                    return ExitCode::from(40);
                }
                return ExitCode::from(exit_code);
            }
        }
    }
    match docsight_worker::run_in_sandbox_with_env(
        Some(&exe),
        &sandbox_policy,
        &raw_args,
        &environment,
    ) {
        Ok(output) => {
            if let Some(handoff) = handoff
                && let Err(error) = handoff.commit(cli.reporting())
            {
                let exit_code = error.exit_code();
                if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope()).is_err()
                {
                    return ExitCode::from(40);
                }
                return ExitCode::from(exit_code);
            }
            if output.exit_code == 0
                && let Some(artifact) = &artifact_handoff
                && let Err(error) = docsight_core::publish_staged_artifacts(
                    artifact.directory.path(),
                    &artifact.allowed,
                )
            {
                let exit_code = error.exit_code();
                if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope()).is_err()
                {
                    return ExitCode::from(40);
                }
                return ExitCode::from(exit_code);
            }
            if io::stdout().write_all(&output.stdout).is_err()
                || io::stderr().write_all(&output.stderr).is_err()
            {
                return ExitCode::from(40);
            }
            ExitCode::from(output.exit_code)
        }
        Err(error) => {
            let exit_code = error.exit_code();
            if emit_error(&error, cli.structured_errors(), cli.agent_error_envelope()).is_err() {
                return ExitCode::from(40);
            }
            ExitCode::from(exit_code)
        }
    }
}

struct ArtifactHandoff {
    directory: tempfile::TempDir,
    allowed: Vec<String>,
    environment: Vec<(String, String)>,
}

fn prepare_artifact_handoff(command: &Command) -> Result<Option<ArtifactHandoff>, DocsightError> {
    let outputs = artifact_output_paths(command);
    if outputs.is_empty() {
        return Ok(None);
    }
    let mut allowed = Vec::with_capacity(outputs.len());
    for path in &outputs {
        allowed.push(path.to_str().map(str::to_owned).ok_or_else(|| {
            DocsightError::InvalidArgument {
                message: format!(
                    "artifact output path is not valid UTF-8: {}",
                    path.display()
                ),
            }
        })?);
    }
    let directory = tempfile::Builder::new()
        .prefix("docsight-artifact-handoff-")
        .tempdir()
        .map_err(|source| DocsightError::Io {
            path: PathBuf::from("<artifact-handoff>"),
            source,
        })?;
    let stage_path = directory
        .path()
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| DocsightError::InvalidArgument {
            message: format!(
                "artifact staging path is not valid UTF-8: {}",
                directory.path().display()
            ),
        })?;
    let grants = serde_json::to_string(std::slice::from_ref(&stage_path)).map_err(|error| {
        DocsightError::BackendFailure {
            backend: "docsight-cli".to_owned(),
            message: error.to_string(),
        }
    })?;
    let environment = vec![
        (
            docsight_core::SANDBOX_ARTIFACT_STAGE_ENV.to_owned(),
            stage_path,
        ),
        (
            docsight_worker::SANDBOX_READ_PATHS_ENV.to_owned(),
            grants.clone(),
        ),
        (docsight_worker::SANDBOX_WRITE_PATHS_ENV.to_owned(), grants),
    ];
    Ok(Some(ArtifactHandoff {
        directory,
        allowed,
        environment,
    }))
}

fn artifact_output_paths(command: &Command) -> Vec<PathBuf> {
    match command {
        Command::Render { out, trace, .. } => {
            let mut paths = vec![out.clone()];
            if let Some(trace) = trace {
                paths.push(trace.clone());
            }
            paths
        }
        Command::ContactSheet { out, .. }
        | Command::Crop { out, .. }
        | Command::Bundle { out, .. } => vec![out.clone()],
        Command::Diff {
            out_dir: Some(out_dir),
            ..
        } => vec![out_dir.clone()],
        _ => Vec::new(),
    }
}

fn cached_document_path(command: &Command) -> Option<&Path> {
    match command {
        Command::Inspect { path, .. }
        | Command::Outline { path, .. }
        | Command::Text { path, .. }
        | Command::Tables { path, .. }
        | Command::Table { path, .. }
        | Command::Page { path, .. }
        | Command::Images { path, .. }
        | Command::Links { path, .. }
        | Command::Evidence { path, .. }
        | Command::Coverage { path, .. }
        | Command::Hit { path, .. }
        | Command::Query { path, .. }
        | Command::Find { path, .. }
        | Command::Overview { path, .. }
        | Command::Focus { path, .. }
        | Command::Peek { path, .. }
        | Command::Context { path, .. }
        | Command::Resolve { path, .. } => Some(path),
        Command::Capabilities { .. }
        | Command::Completions { .. }
        | Command::Render { .. }
        | Command::ContactSheet { .. }
        | Command::Crop { .. }
        | Command::Diff { .. }
        | Command::Fingerprint { .. }
        | Command::Bundle { .. }
        | Command::Replay { .. }
        | Command::Verify { .. }
        | Command::Cache { .. }
        | Command::Batch
        | Command::Mcp { .. } => None,
    }
}

fn validate_cache_arguments(cli: &Cli) -> Result<(), DocsightError> {
    if std::env::var_os(cache::CACHE_HANDOFF_ENV).is_some()
        && std::env::var_os(docsight_worker::SANDBOX_CHILD_ENV).is_none()
    {
        return Err(DocsightError::InvalidArgument {
            message: format!(
                "{} is reserved for sandbox workers",
                cache::CACHE_HANDOFF_ENV
            ),
        });
    }
    let maintenance = matches!(cli.command, Command::Cache { .. });
    if cli.cache_dir.is_none() {
        if cli.cache_max_bytes.is_some() || cli.cache_max_entries.is_some() {
            return Err(DocsightError::InvalidArgument {
                message: "--cache-max-bytes and --cache-max-entries require --cache-dir".to_owned(),
            });
        }
        if maintenance {
            return Err(DocsightError::InvalidArgument {
                message: "cache maintenance requires --cache-dir".to_owned(),
            });
        }
        return Ok(());
    }
    if maintenance {
        if cli.sandbox {
            return Err(DocsightError::InvalidArgument {
                message: "cache maintenance does not parse documents and cannot run with --sandbox"
                    .to_owned(),
            });
        }
        if cli.has_machine_output_limits() {
            return Err(DocsightError::InvalidArgument {
                message: "cache maintenance reports are unbounded and cannot be combined with machine-output limits"
                    .to_owned(),
            });
        }
        return Ok(());
    }
    if cached_document_path(&cli.command).is_none() {
        return Err(DocsightError::InvalidArgument {
            message: format!(
                "--cache-dir applies only to commands that load the document IR: {}",
                cache::CACHED_COMMANDS.join(", ")
            ),
        });
    }
    if cli.password_file.is_some()
        || cli.password_before_file.is_some()
        || cli.password_after_file.is_some()
    {
        return Err(DocsightError::InvalidArgument {
            message: "--cache-dir cannot be combined with password files because decrypted document content is never persisted"
                .to_owned(),
        });
    }
    Ok(())
}

fn execute(cli: &Cli) -> Result<(), DocsightError> {
    validate_cache_arguments(cli)?;
    if cli.ndjson && (cli.budget.is_some() || cli.budget_profile.is_some()) {
        return Err(DocsightError::InvalidArgument {
            message: "--budget and --budget-profile require a bounded JSON envelope; use --max-bytes for NDJSON streams"
                .to_owned(),
        });
    }
    if matches!(cli.command, Command::Capabilities { .. })
        && (cli.has_machine_output_limits() || cli.has_resource_budget_flags())
    {
        return Err(DocsightError::InvalidArgument {
            message: "resource and output limits apply to document operations, not capabilities"
                .to_owned(),
        });
    }
    if matches!(cli.command, Command::Completions { .. })
        && (cli.is_agent_json(false) || cli.ndjson)
    {
        return Err(DocsightError::InvalidArgument {
            message: "completions emits a shell script for human setup and cannot be combined with --agent, --ndjson or machine-output limits"
                .to_owned(),
        });
    }
    let is_diff = matches!(cli.command, Command::Diff { .. });
    let is_mcp = matches!(cli.command, Command::Mcp { .. });
    if is_mcp
        && (cli.has_machine_output_limits()
            || cli.has_resource_budget_flags()
            || cli.sandbox
            || cli.ndjson)
    {
        return Err(DocsightError::InvalidArgument {
            message: "MCP limits and mandatory per-call isolation are configured through --policy"
                .to_owned(),
        });
    }
    if is_diff && !cli.ndjson && (cli.max_items.is_some() || cli.continue_token.is_some()) {
        return Err(DocsightError::InvalidArgument {
            message: "diff pagination with --max-items or --continue requires --ndjson streaming"
                .to_owned(),
        });
    }
    if is_diff && cli.password_file.is_some() {
        return Err(DocsightError::InvalidArgument {
            message: "diff requires --password-before-file and --password-after-file instead of --password-file"
                .to_owned(),
        });
    }
    if !is_diff
        && !is_mcp
        && (cli.password_before_file.is_some() || cli.password_after_file.is_some())
    {
        return Err(DocsightError::InvalidArgument {
            message: "--password-before-file and --password-after-file apply only to diff or MCP host configuration"
                .to_owned(),
        });
    }
    if !is_diff
        && cli.password_file.is_some()
        && matches!(
            cli.command,
            Command::Capabilities { .. }
                | Command::Completions { .. }
                | Command::Fingerprint { .. }
                | Command::Cache { .. }
        )
    {
        return Err(DocsightError::InvalidArgument {
            message: "--password-file applies only to operations that decrypt PDF content"
                .to_owned(),
        });
    }
    let primary_storage: Option<PdfPassword>;
    let before_storage: Option<PdfPassword>;
    let after_storage: Option<PdfPassword>;
    if is_mcp {
        primary_storage = None;
        before_storage = None;
        after_storage = None;
    } else if is_diff {
        primary_storage = None;
        before_storage = cli
            .password_before_file
            .as_deref()
            .map(read_pdf_password)
            .transpose()?;
        after_storage = cli
            .password_after_file
            .as_deref()
            .map(read_pdf_password)
            .transpose()?;
    } else {
        primary_storage = cli
            .password_file
            .as_deref()
            .map(read_pdf_password)
            .transpose()?;
        before_storage = None;
        after_storage = None;
    }
    let password = primary_storage
        .as_ref()
        .map(PdfPassword::as_bytes)
        .unwrap_or_default();
    let password_before = before_storage
        .as_ref()
        .map(PdfPassword::as_bytes)
        .unwrap_or_default();
    let password_after = after_storage
        .as_ref()
        .map(PdfPassword::as_bytes)
        .unwrap_or_default();
    let limits = cli.query_limits();
    let quiet = cli.quiet_mode();
    let json_errors = cli.structured_errors();
    let cache_settings = cli
        .cache_settings()
        .filter(|_| cached_document_path(&cli.command).is_some());
    let budget = cli.resource_budget()?;
    let loader = DocumentLoader::for_invocation(
        password,
        cache_settings.as_ref(),
        cli.reporting(),
        budget.max_document_bytes,
    )?
    .with_budget(budget.clone());
    match &cli.command {
        Command::Capabilities { json } => capabilities(cli.is_agent_json(*json), cli.ndjson),
        Command::Cache { action } => {
            let settings = cli
                .cache_settings()
                .ok_or_else(|| DocsightError::InvalidArgument {
                    message: "cache maintenance requires --cache-dir".to_owned(),
                })?;
            let (action, json) = action.action();
            cache::cache_command(
                &settings,
                action,
                cli.is_agent_json(json),
                cli.ndjson,
                cli.reporting(),
            )
        }
        Command::Completions { shell } => completions(*shell),
        Command::Inspect { path, json } => inspect(
            path,
            &loader,
            cli.is_agent_json(*json),
            cli.ndjson,
            &limits,
            quiet,
            json_errors,
        ),
        Command::Outline { path, json } => outline(
            path,
            &loader,
            cli.is_agent_json(*json),
            cli.ndjson,
            &limits,
            quiet,
            json_errors,
        ),
        Command::Text { path, json } => document_text(
            path,
            &loader,
            cli.is_agent_json(*json),
            cli.ndjson,
            &limits,
            quiet,
            json_errors,
        ),
        Command::Tables {
            path,
            json,
            semantic_only,
        } => tables(
            path,
            &loader,
            cli.is_agent_json(*json),
            cli.ndjson,
            *semantic_only,
            &limits,
            quiet,
            json_errors,
        ),
        Command::Table {
            path,
            object,
            format,
            semantic_only,
        } => table(TableCommandArgs {
            path,
            loader: &loader,
            object,
            format: *format,
            semantic_only: *semantic_only,
            json: cli.is_agent_json(*format == TableFormat::Json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
        }),
        Command::Page { path, page, json } => page_command(PageCommandArgs {
            path,
            number: *page,
            loader: &loader,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
        }),
        Command::Render {
            path,
            page,
            dpi,
            out,
            trace,
        } => render(RenderCommandArgs {
            path,
            password,
            target: RenderTarget::Page { page: *page },
            dpi: *dpi,
            out,
            trace: trace.as_deref(),
            command: "render",
            json: cli.is_agent_json(false),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
            max_document_bytes: budget.max_document_bytes,
            budget: &budget,
        }),
        Command::ContactSheet {
            path,
            pages,
            dpi,
            out,
        } => contact_sheet(ContactSheetCommandArgs {
            path,
            password,
            pages: parse_contact_sheet_pages(pages, budget.max_contact_sheet_pages)
                .map_err(|message| DocsightError::InvalidArgument { message })?,
            dpi: *dpi,
            out,
            json: cli.is_agent_json(false),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
            max_document_bytes: budget.max_document_bytes,
            budget: &budget,
        }),
        Command::Crop {
            path,
            page,
            bbox,
            object,
            dpi,
            out,
        } => {
            let target = match (page, bbox, object) {
                (Some(page), Some(bbox), None) => RenderTarget::Region {
                    page: *page,
                    bbox: *bbox,
                },
                (None, None, Some(id)) => RenderTarget::Object { id: id.clone() },
                _ => {
                    return Err(DocsightError::InvalidArgument {
                        message: "crop requires either --page with --bbox or only --object"
                            .to_owned(),
                    });
                }
            };
            render(RenderCommandArgs {
                path,
                password,
                target,
                dpi: *dpi,
                out,
                trace: None,
                command: "crop",
                json: cli.is_agent_json(false),
                ndjson: cli.ndjson,
                limits: &limits,
                quiet,
                json_errors,
                max_document_bytes: budget.max_document_bytes,
                budget: &budget,
            })
        }
        Command::Images {
            path,
            json,
            semantic_only,
        } => images(
            path,
            &loader,
            cli.is_agent_json(*json),
            cli.ndjson,
            *semantic_only,
            &limits,
            quiet,
            json_errors,
        ),
        Command::Links {
            path,
            json,
            semantic_only,
        } => links(
            path,
            &loader,
            cli.is_agent_json(*json),
            cli.ndjson,
            *semantic_only,
            &limits,
            quiet,
            json_errors,
        ),
        Command::Diff {
            before,
            after,
            summary,
            json,
            visual,
            dpi,
            threshold,
            out_dir,
        } => diff(DiffCommandArgs {
            before,
            after,
            password_before,
            password_after,
            summary: *summary,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            out_dir: out_dir.as_deref(),
            options: DiffOptions {
                visual: *visual,
                dpi: *dpi,
                threshold: *threshold,
                emit_visual_artifacts: out_dir.is_some(),
            },
            limits: &limits,
            quiet,
            json_errors,
            max_document_bytes: budget.max_document_bytes,
            budget: &budget,
        }),
        Command::Fingerprint { path, json } => fingerprint(
            path,
            cli.is_agent_json(*json),
            cli.ndjson,
            &limits,
            quiet,
            json_errors,
            budget.max_document_bytes,
        ),
        Command::Evidence {
            path,
            object,
            render_dpi,
            json,
        } => evidence(EvidenceArgs {
            path,
            loader: &loader,
            object,
            render_dpi: *render_dpi,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
        }),
        Command::Bundle {
            path,
            page,
            bbox,
            object,
            dpi,
            include_crop,
            out,
            json,
        } => bundle(BundleArgs {
            path,
            password,
            page: *page,
            bbox: *bbox,
            object: object.as_deref(),
            dpi: *dpi,
            include_crop: *include_crop,
            out,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
            max_document_bytes: budget.max_document_bytes,
            budget: &budget,
        }),
        Command::Replay {
            trace,
            verify,
            json,
        } => replay(ReplayArgs {
            trace,
            password,
            verify: *verify,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
            max_document_bytes: budget.max_document_bytes,
        }),
        Command::Verify { bundle, json } => verify(VerifyArgs {
            bundle,
            password,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
            max_document_bytes: budget.max_document_bytes,
            budget: &budget,
        }),
        Command::Coverage {
            path,
            page,
            regions,
            json,
        } => coverage(CoverageArgs {
            path,
            loader: &loader,
            page: *page,
            regions: *regions,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
        }),
        Command::Hit {
            path,
            page,
            point,
            bbox,
            json,
        } => hit(HitArgs {
            path,
            loader: &loader,
            page: *page,
            point: point.as_deref(),
            bbox: bbox.as_deref(),
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
        }),
        Command::Find {
            path,
            pattern,
            regex,
            ignore_case,
            kind,
            pages,
            bbox,
            json,
        } => find_command(FindArgs {
            path,
            loader: &loader,
            pattern,
            regex: *regex,
            ignore_case: *ignore_case,
            kinds: kind,
            pages: *pages,
            bbox: *bbox,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
        }),
        Command::Query {
            path,
            expression,
            json,
        } => query(QueryArgs {
            path,
            loader: &loader,
            expression,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
        }),
        Command::Overview { path, json } => overview(OverviewArgs {
            path,
            loader: &loader,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
        }),
        Command::Focus {
            path,
            target,
            pages,
            related,
            json,
        } => focus(FocusArgs {
            path,
            loader: &loader,
            target: target.as_deref(),
            pages: *pages,
            related: *related,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
        }),
        Command::Peek {
            path,
            page,
            pages,
            object,
            section,
            related,
            json,
        } => peek(PeekArgs {
            path,
            loader: &loader,
            page: *page,
            pages: *pages,
            object: object.as_deref(),
            section: *section,
            related: *related,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
        }),
        Command::Context {
            path,
            object,
            find,
            kind,
            include,
            json,
        } => context(ContextArgs {
            path,
            loader: &loader,
            object: object.as_deref(),
            find: find.as_deref(),
            kind: kind.map(Into::into),
            include,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
        }),
        Command::Resolve {
            path,
            text,
            kind,
            pages,
            json,
        } => resolve(ResolveArgs {
            path,
            loader: &loader,
            text,
            kind: kind.map(Into::into),
            pages: *pages,
            json: cli.is_agent_json(*json),
            ndjson: cli.ndjson,
            limits: &limits,
            quiet,
            json_errors,
        }),
        Command::Batch => batch::run_batch(cli),
        Command::Mcp { policy } => mcp::run_mcp_server(cli, policy),
    }
}

const ERROR_ENVELOPE_SCHEMA: &str = "https://docsight.dev/schemas/v2/error-envelope.json";

const SUMMARY_CAPABILITIES: &str = "discover the machine contract and command surface";
const SUMMARY_BATCH: &str = "execute NDJSON inspection operations against a shared session cache";
const SUMMARY_MCP: &str = "run Model Context Protocol (MCP) server on stdio";
const SUMMARY_COMPLETIONS: &str = "generate a shell completion script for interactive use";
const SUMMARY_INSPECT: &str = "summarize format, counts, capabilities and fidelity";
const SUMMARY_OUTLINE: &str = "return headings in reading order";
const SUMMARY_TEXT: &str = "return text blocks and deterministic continuation";
const SUMMARY_TABLES: &str = "list structural or inferred tables with confidence";
const SUMMARY_TABLE: &str = "export one table or return its machine record";
const SUMMARY_PAGE: &str = "return page geometry, spans and overlays";
const SUMMARY_IMAGES: &str = "list figure resources and placements";
const SUMMARY_LINKS: &str = "list link metadata without fetching targets";
const SUMMARY_RENDER: &str =
    "write a PNG artifact with provenance metadata and optional deterministic trace";
const SUMMARY_CONTACT_SHEET: &str =
    "write a bounded deterministic PNG contact sheet for selected pages";
const SUMMARY_CROP: &str = "write a page or object crop with provenance metadata";
const SUMMARY_DIFF: &str = "compare changes with evidence-backed cross-version lineage";
const SUMMARY_FINGERPRINT: &str = "return reproducibility inputs and result fingerprint";
const SUMMARY_EVIDENCE: &str = "return provenance and fidelity for one object";
const SUMMARY_BUNDLE: &str =
    "write a self-contained verifiable proof bundle for page, region or object evidence";
const SUMMARY_REPLAY: &str = "verify a deterministic trace using its embedded document bytes";
const SUMMARY_VERIFY: &str = "verify a self-contained proof bundle offline";
const SUMMARY_COVERAGE: &str = "return per-dimension fidelity and reason codes";
const SUMMARY_HIT: &str = "resolve a point or region to document objects";
const SUMMARY_QUERY: &str = "run constrained structural and spatial DQL selectors in page points";
const SUMMARY_FIND: &str =
    "find every literal or regex occurrence at object granularity with page-local geometry";
const SUMMARY_OVERVIEW: &str =
    "return bounded headings, tables and figures for document navigation";
const SUMMARY_FOCUS: &str = "return a bounded semantic neighborhood around an object or page range";
const SUMMARY_PEEK: &str =
    "return a compact structural projection for a page, range, object or section";
const SUMMARY_CONTEXT: &str =
    "aggregate selected content, neighborhood, geometry, fidelity and provenance";
const SUMMARY_CACHE: &str =
    "inspect, verify, prune or clear the opt-in content-addressed document IR cache";
const SUMMARY_RESOLVE: &str =
    "rank deterministic descriptor matches with explainable component scores";

const ALL_DOCUMENT_FORMATS: &[&str] = &["docx", "pdf"];
const DOCX_PDF_FORMATS: &[&str] = &["docx", "pdf"];
const NO_DOCUMENT_FORMATS: &[&str] = &[];
const OUTPUT_MODES: &[&str] = &["json", "ndjson"];
const AGENT_LIMITS: &[&str] = &[
    "--max-document-bytes",
    "--max-bytes",
    "--max-items",
    "--text-limit",
    "--continue",
    "--select",
    "--budget",
    "--budget-profile",
    "--warning-mode",
];
const DEFAULT_QUERY_ITEMS: usize = 100;
const DEFAULT_VIEWPORT_ITEMS: usize = 64;
const DEFAULT_PEEK_ITEMS: usize = 32;
const DEFAULT_RESOLVE_ITEMS: usize = 20;

fn bounded_machine_limits(limits: &QueryLimits, default_max_items: usize) -> QueryLimits {
    let mut effective = limits.clone();
    if effective.max_items.is_none() {
        effective.max_items = Some(default_max_items);
    }
    effective
}

fn capabilities(json: bool, ndjson: bool) -> Result<(), DocsightError> {
    let result = AgentCapabilitiesResult {
        profile: "agent-first-v1",
        protocol: docsight_agent::AGENT_SCHEMA,
        projection_schema: "https://docsight.dev/schemas/v2/projected-result.json",
        error_schema: ERROR_ENVELOPE_SCHEMA,
        error_channel: "stderr",
        errors: AgentErrorContract {
            channel: "stderr",
            schema: ERROR_ENVELOPE_SCHEMA,
            success_exit_code: docsight_core::SUCCESS_EXIT_CODE,
            codes: docsight_core::ERROR_CATALOG,
        },
        invocation_prefix: "docsight --agent",
        sandbox: AgentSandboxCapability {
            flag: "--sandbox",
            agent_default: false,
            recommended_for_untrusted_input: true,
            supported_platforms: &["linux", "macos", "windows"],
            enforced_controls: &[
                "memory",
                "cpu",
                "network",
                "filesystem",
                "isolated_temp_directory",
                "bounded_output",
            ],
            unsupported_platform_behavior: "reject",
            failure_mode: "fail_closed",
        },
        pdf_password: AgentPdfPasswordCapability {
            flag: "--password-file",
            diff_flags: &["--password-before-file", "--password-after-file"],
            applies_to: &["pdf"],
            transport: "file",
            file_format: "one byte string line with an optional LF or CRLF terminator",
            maximum_password_bytes: MAX_PDF_PASSWORD_BYTES,
            supported_algorithms: &["rc4-40", "rc4-128", "aes-128", "aes-256-partial"],
            limitations: &[
                "AES-256 encrypted object streams are not supported",
                "AES-256 per-object Crypt overrides are not supported",
                "AES-256 password normalization is not implemented",
            ],
            encrypted_document_exit_code: docsight_core::DocsightError::EncryptedDocument
                .exit_code(),
            secret_in_argv: false,
            secret_persisted: false,
            failure_mode: "reject",
        },
        cache: AgentCacheCapability {
            flag: "--cache-dir",
            limit_flags: &["--cache-max-bytes", "--cache-max-entries"],
            agent_default: false,
            artifact: "document-ir",
            layout: cache::CACHE_LAYOUT,
            applies_to_commands: cache::CACHED_COMMANDS,
            maintenance_command: "cache",
            maintenance_actions: cache::CACHE_MAINTENANCE_ACTIONS,
            key_components: cache::CACHE_KEY_COMPONENTS,
            default_max_bytes: docsight_cache::DEFAULT_CACHE_MAX_BYTES,
            default_max_entries: docsight_cache::DEFAULT_CACHE_MAX_ENTRIES,
            write_mode: "atomic_no_clobber",
            invalid_entry_behavior: "quarantine_and_reparse",
            sandbox_behavior: "parent_process_owns_cache",
            password_file_behavior: "reject",
            output_identity: "byte_identical",
            failure_mode: "fail_closed",
        },
        document_formats: ALL_DOCUMENT_FORMATS,
        output_modes: OUTPUT_MODES,
        agent_defaults: "JSON on stdout, no diagnostics on stderr, structured errors on stderr",
        limits: AGENT_LIMITS,
        ingestion_limits: docsight_ingest::INGESTION_LIMITS,
        coordinate_system: "points at 1/72 inch with page origin at the top-left",
        commands: vec![
            CommandCapability {
                name: "capabilities",
                summary: SUMMARY_CAPABILITIES,
                invocation: "capabilities",
                formats: NO_DOCUMENT_FORMATS,
                ndjson: true,
                ndjson_events: &["capabilities"],
                bounded: false,
                result_schema: Some("https://docsight.dev/schemas/v2/capabilities-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "completions",
                summary: SUMMARY_COMPLETIONS,
                invocation: "completions <bash|elvish|fish|powershell|zsh>",
                formats: NO_DOCUMENT_FORMATS,
                ndjson: false,
                ndjson_events: &[],
                bounded: false,
                result_schema: None,
                result_root: None,
            },
            CommandCapability {
                name: "inspect",
                summary: SUMMARY_INSPECT,
                invocation: "inspect <path>",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["inspect"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/inspect-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "outline",
                summary: SUMMARY_OUTLINE,
                invocation: "outline <path>",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["heading"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/outline-result.json"),
                result_root: Some("headings"),
            },
            CommandCapability {
                name: "text",
                summary: SUMMARY_TEXT,
                invocation: "text <path>",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["block"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/text-result.json"),
                result_root: Some("blocks"),
            },
            CommandCapability {
                name: "tables",
                summary: SUMMARY_TABLES,
                invocation: "tables <path> [--semantic-only]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["table"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/tables-result.json"),
                result_root: Some("tables"),
            },
            CommandCapability {
                name: "table",
                summary: SUMMARY_TABLE,
                invocation: "table <path> <object> [--format json|markdown|csv|html|tsv] [--semantic-only]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["table"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/table-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "page",
                summary: SUMMARY_PAGE,
                invocation: "page <path> <page>",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["page.begin", "span", "overlay", "page.end"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/page-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "images",
                summary: SUMMARY_IMAGES,
                invocation: "images <path> [--semantic-only]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["image"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/images-result.json"),
                result_root: Some("images"),
            },
            CommandCapability {
                name: "links",
                summary: SUMMARY_LINKS,
                invocation: "links <path> [--semantic-only]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["link"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/links-result.json"),
                result_root: Some("links"),
            },
            CommandCapability {
                name: "render",
                summary: SUMMARY_RENDER,
                invocation: "render <path> --page <page> --out <png> [--dpi <dpi>] [--trace <dstrace>]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["render"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/render-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "contact-sheet",
                summary: SUMMARY_CONTACT_SHEET,
                invocation: "contact-sheet <path> --pages <pages> --out <png> [--dpi <dpi>]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["contact-sheet"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/contact-sheet-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "crop",
                summary: SUMMARY_CROP,
                invocation: "crop <path> (--object <id> | --page <page> --bbox <x0,y0,x1,y1>) --out <png> [--dpi <dpi>]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["crop"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/render-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "diff",
                summary: SUMMARY_DIFF,
                invocation: "diff <before> <after> [--password-before-file <path>] [--password-after-file <path>] [--visual] [--dpi <dpi>] [--threshold <0..255>] [--out-dir <directory>]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &[
                    "diff.summary",
                    "diff.visual",
                    "diff.visual.page",
                    "diff.lineage",
                    "diff.semantic",
                ],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/diff-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "fingerprint",
                summary: SUMMARY_FINGERPRINT,
                invocation: "fingerprint <path>",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["fingerprint"],
                bounded: false,
                result_schema: Some("https://docsight.dev/schemas/v2/fingerprint-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "evidence",
                summary: SUMMARY_EVIDENCE,
                invocation: "evidence <path> <object> [--render-dpi <dpi>]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["evidence"],
                bounded: false,
                result_schema: Some("https://docsight.dev/schemas/v2/evidence-record.json"),
                result_root: None,
            },
            CommandCapability {
                name: "bundle",
                summary: SUMMARY_BUNDLE,
                invocation: "bundle <path> [--object <id> | --page <page> [--bbox <x0,y0,x1,y1>]] --out <dse> [--include-crop] [--dpi <dpi>]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["bundle"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/bundle-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "replay",
                summary: SUMMARY_REPLAY,
                invocation: "replay <dstrace> --verify",
                formats: NO_DOCUMENT_FORMATS,
                ndjson: true,
                ndjson_events: &["replay"],
                bounded: false,
                result_schema: Some("https://docsight.dev/schemas/v2/replay-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "verify",
                summary: SUMMARY_VERIFY,
                invocation: "verify <dse>",
                formats: NO_DOCUMENT_FORMATS,
                ndjson: true,
                ndjson_events: &["verify"],
                bounded: false,
                result_schema: Some("https://docsight.dev/schemas/v2/verify-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "coverage",
                summary: SUMMARY_COVERAGE,
                invocation: "coverage <path> [--page <page>] [--regions]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["coverage.global", "coverage.page"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/coverage-report.json"),
                result_root: None,
            },
            CommandCapability {
                name: "hit",
                summary: SUMMARY_HIT,
                invocation: "hit <path> --page <page> (--point <x,y> | --bbox <x0,y0,x1,y1>)",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["hit"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/hit-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "query",
                summary: SUMMARY_QUERY,
                invocation: "query <path> <expression>",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["query.summary", "query.match"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/spatial-query-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "find",
                summary: SUMMARY_FIND,
                invocation: "find <path> <pattern> [--regex] [--ignore-case] [--kind <kinds>] [--pages <start..end>] [--bbox <x0,y0,x1,y1>]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["find.summary", "find.match"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/find-result.json"),
                result_root: Some("matches"),
            },
            CommandCapability {
                name: "overview",
                summary: SUMMARY_OVERVIEW,
                invocation: "overview <path>",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["overview.summary", "overview.landmark"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/overview-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "focus",
                summary: SUMMARY_FOCUS,
                invocation: "focus <path> (<object> | --pages <start..end>) [--related]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["focus.summary", "focus.object", "focus.visual_reference"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/semantic-viewport.json"),
                result_root: None,
            },
            CommandCapability {
                name: "peek",
                summary: SUMMARY_PEEK,
                invocation: "peek <path> (--page <page> | --pages <start..end> | --object <id> | --section <index>) [--related]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["peek.summary", "peek.object"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/peek-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "context",
                summary: SUMMARY_CONTEXT,
                invocation: "context <path> (<object> | --find <text>) [--kind <kind>] [--include <classes>]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["context", "context.candidate"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/context-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "resolve",
                summary: SUMMARY_RESOLVE,
                invocation: "resolve <path> --text <text> [--kind <kind>] [--pages <start..end>]",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["resolve.summary", "resolve.candidate"],
                bounded: true,
                result_schema: Some("https://docsight.dev/schemas/v2/resolve-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "cache",
                summary: SUMMARY_CACHE,
                invocation: "cache <stats|verify|prune|clear> --cache-dir <path>",
                formats: NO_DOCUMENT_FORMATS,
                ndjson: true,
                ndjson_events: &["cache"],
                bounded: false,
                result_schema: Some("https://docsight.dev/schemas/v2/cache-result.json"),
                result_root: None,
            },
            CommandCapability {
                name: "batch",
                summary: SUMMARY_BATCH,
                invocation: "batch",
                formats: DOCX_PDF_FORMATS,
                ndjson: true,
                ndjson_events: &["result", "error"],
                bounded: false,
                result_schema: None,
                result_root: None,
            },
            CommandCapability {
                name: "mcp",
                summary: SUMMARY_MCP,
                invocation: "mcp --policy <file>",
                formats: DOCX_PDF_FORMATS,
                ndjson: false,
                ndjson_events: &[],
                bounded: false,
                result_schema: None,
                result_root: None,
            },
        ],
    };

    if ndjson {
        let stdout = io::stdout();
        let mut writer = stdout.lock();
        let meta = serde_json::json!({
            "seq": 1,
            "type": "meta",
            "schema": docsight_agent::AGENT_SCHEMA,
            "engine": env!("CARGO_PKG_VERSION"),
            "scope": "capabilities",
        });
        let mut item = serde_json::to_value(&result).map_err(output_serialization_error)?;
        let fields = item.as_object_mut().ok_or_else(|| {
            output_serialization_error(serde_json::Error::io(io::Error::other(
                "capabilities result must serialize to an object",
            )))
        })?;
        fields.insert("seq".to_owned(), serde_json::json!(2));
        fields.insert("type".to_owned(), serde_json::json!("capabilities"));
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
        let value = CapabilitiesEnvelope {
            schema: docsight_agent::AGENT_SCHEMA,
            engine: env!("CARGO_PKG_VERSION"),
            result,
        };
        let stdout = io::stdout();
        let mut writer = stdout.lock();
        serde_json::to_writer(&mut writer, &value).map_err(output_serialization_error)?;
        writer.write_all(b"\n").map_err(stdout_error)?;
        return Ok(());
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "Profile: {}", result.profile).map_err(stdout_error)?;
    writeln!(writer, "Protocol: {}", result.protocol).map_err(stdout_error)?;
    writeln!(writer, "Formats: {}", result.document_formats.join(", ")).map_err(stdout_error)?;
    writeln!(writer, "Output: {}", result.agent_defaults).map_err(stdout_error)?;
    writeln!(
        writer,
        "Errors: {} (stdout carries no bytes on errors)",
        result.error_channel
    )
    .map_err(stdout_error)?;
    for command in result.commands {
        writeln!(writer, "{}: {}", command.name, command.summary).map_err(stdout_error)?;
    }
    Ok(())
}

const COMPLETION_STACK_BYTES: usize = 32 * 1024 * 1024;

fn completions(shell: Shell) -> Result<(), DocsightError> {
    let script = std::thread::Builder::new()
        .name("docsight-completions".to_owned())
        .stack_size(COMPLETION_STACK_BYTES)
        .spawn(move || {
            let mut command = Cli::command();
            command.set_bin_name("docsight");
            command.build();
            let mut buffer = Vec::new();
            shell
                .try_generate(&command, &mut buffer)
                .map_err(stdout_error)?;
            Ok::<Vec<u8>, DocsightError>(buffer)
        })
        .map_err(|source| DocsightError::Io {
            path: PathBuf::from("<completions>"),
            source,
        })?
        .join()
        .map_err(|_| DocsightError::BackendFailure {
            backend: "docsight-cli".to_owned(),
            message: "completion generation did not complete".to_owned(),
        })??;
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writer.write_all(&script).map_err(stdout_error)?;
    writer.flush().map_err(stdout_error)
}

fn inspect(
    path: &PathBuf,
    loader: &DocumentLoader<'_>,
    json: bool,
    ndjson: bool,
    limits: &QueryLimits,
    quiet: bool,
    json_errors: bool,
) -> Result<(), DocsightError> {
    let source = loader.open_source(path)?;
    let (result, warnings) = inspect_source(&source, loader)?;

    if ndjson {
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            limits.clone(),
            "inspect".into(),
            source.sha256().to_owned(),
            1,
        )?;
        writer.write_meta(&(&source).into())?;
        let val = serde_json::to_value(&result).map_err(output_serialization_error)?;
        writer.write_item("inspect", &val)?;
        writer.write_warnings(&warnings)?;
        writer.finish()?;
        return Ok(());
    }

    if json {
        return write_single_json(&source, &result, warnings, limits);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(
        writer,
        "DOCSIGHT {} | {}",
        env!("CARGO_PKG_VERSION"),
        result.format
    )
    .map_err(stdout_error)?;
    writeln!(writer, "Digest  sha256:{}", source.sha256()).map_err(stdout_error)?;
    writeln!(writer, "Bytes   {}", result.size_bytes).map_err(stdout_error)?;
    if let Some(paragraphs) = result.paragraphs {
        writeln!(writer, "Paragraphs  {paragraphs}").map_err(stdout_error)?;
    }
    if let Some(headings) = result.headings {
        writeln!(writer, "Headings    {headings}").map_err(stdout_error)?;
    }
    if let Some(tables) = result.tables {
        writeln!(writer, "Tables      {tables}").map_err(stdout_error)?;
    }
    if let Some(figures) = result.figures
        && figures > 0
    {
        writeln!(writer, "Figures     {figures}").map_err(stdout_error)?;
    }
    if let Some(comments) = result.comments
        && comments > 0
    {
        writeln!(writer, "Comments    {comments}").map_err(stdout_error)?;
    }
    if let Some(tracked) = result.tracked {
        writeln!(
            writer,
            "Tracked     {} insertions / {} deletions",
            tracked.insertions, tracked.deletions
        )
        .map_err(stdout_error)?;
    }
    if let Some(pages) = result.pages {
        writeln!(writer, "Pages       {pages}").map_err(stdout_error)?;
    }
    emit_warnings(&warnings, quiet, json_errors)
}

pub(crate) fn inspect_source(
    source: &DocumentSource,
    loader: &DocumentLoader<'_>,
) -> Result<(InspectResult, Vec<Diagnostic>), DocsightError> {
    match source.format() {
        DocumentFormat::Docx => {
            let document = loader.load(source)?;
            inspect_result_from_document(source, &document)
        }
        DocumentFormat::Pdf => inspect_pdf_source(source, loader),
    }
}

pub(crate) fn inspect_result_from_document(
    source: &DocumentSource,
    document: &Document,
) -> Result<(InspectResult, Vec<Diagnostic>), DocsightError> {
    match source.format() {
        DocumentFormat::Docx => {
            let paragraphs = document.paragraphs().count() + document.list_items().count();
            let tracked = (document.tracked_changes.insertions > 0
                || document.tracked_changes.deletions > 0)
                .then_some(document.tracked_changes.clone());
            let capability_details = InspectCapabilityDetails::from_document(document);
            let result = InspectResult {
                format: source.format(),
                size_bytes: source.size_bytes(),
                capabilities: capability_details.available(),
                source_faithful: capability_details.source_faithful(),
                capability_details,
                blocks_by_kind: text_blocks_by_kind(document),
                paragraphs: Some(paragraphs),
                headings: Some(document.headings().count()),
                tables: Some(document.tables().count()),
                figures: Some(document.figures().count()),
                comments: Some(document.comments.len()),
                tracked,
                pages: (!document.pages.is_empty())
                    .then(|| {
                        u32::try_from(document.pages.len()).map_err(|_| {
                            DocsightError::ResourceLimit {
                                resource: "document pages".to_owned(),
                                limit: u64::from(u32::MAX),
                            }
                        })
                    })
                    .transpose()?,
                engine: None,
            };
            Ok((result, document.warnings.clone()))
        }
        DocumentFormat::Pdf => {
            let pages = Some(u32::try_from(document.pages.len()).map_err(|_| {
                DocsightError::ResourceLimit {
                    resource: "document pages".to_owned(),
                    limit: u64::from(u32::MAX),
                }
            })?);
            let warnings = document.warnings.clone();
            let capability_details = InspectCapabilityDetails::from_document(document);
            let result = InspectResult {
                format: DocumentFormat::Pdf,
                size_bytes: source.size_bytes(),
                capabilities: capability_details.available(),
                source_faithful: capability_details.source_faithful(),
                capability_details,
                blocks_by_kind: text_blocks_by_kind(document),
                paragraphs: Some(document.paragraphs().count()),
                headings: Some(document.headings().count()),
                tables: Some(document.tables().count()),
                figures: Some(document.figures().count()),
                comments: None,
                tracked: None,
                pages,
                engine: Some(ENGINE_NAME),
            };
            Ok((result, warnings))
        }
    }
}

fn inspect_pdf_source(
    source: &DocumentSource,
    loader: &DocumentLoader<'_>,
) -> Result<(InspectResult, Vec<Diagnostic>), DocsightError> {
    let document = loader.load_with(source, || {
        PdfDocument::open_with_password_and_budget(source, loader.password(), loader.budget())?
            .to_document()
    })?;
    inspect_result_from_document(source, &document)
}

pub(crate) fn document_outline(document: &Document) -> Vec<HeadingRecord> {
    document
        .headings()
        .map(|(block, heading)| HeadingRecord {
            id: block.id,
            level: heading.level,
            text: heading.text.clone(),
            source: block.source.path.clone(),
        })
        .collect()
}

fn outline(
    path: &PathBuf,
    loader: &DocumentLoader<'_>,
    json: bool,
    ndjson: bool,
    limits: &QueryLimits,
    quiet: bool,
    json_errors: bool,
) -> Result<(), DocsightError> {
    let source = loader.open_source(path)?;
    let document = loader.load_semantic(&source)?;
    let headings = document_outline(&document);

    if ndjson {
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            limits.clone(),
            "outline".into(),
            source.sha256().to_owned(),
            headings.len(),
        )?;
        writer.write_meta(&(&source).into())?;
        for heading in &headings {
            let val = serde_json::to_value(heading).map_err(output_serialization_error)?;
            if !writer.write_item("heading", &val)? {
                break;
            }
        }
        writer.write_warnings(&document.warnings)?;
        writer.finish()?;
        return Ok(());
    }

    if json {
        let envelope = apply_bounded_collection(
            &headings,
            limits,
            "outline",
            &source,
            document.warnings,
            |h| {
                serde_json::to_value(OutlineResult { headings: h })
                    .map_err(output_serialization_error)
            },
        )?;
        return write_envelope_mode(&envelope, limits.warning_mode);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    for heading in &headings {
        let indentation = "  ".repeat(usize::from(heading.level.saturating_sub(1)));
        writeln!(writer, "{indentation}[{}] {}", heading.id, heading.text).map_err(stdout_error)?;
    }
    emit_warnings(&document.warnings, quiet, json_errors)
}

struct PageCommandArgs<'a> {
    path: &'a PathBuf,
    number: u32,
    loader: &'a DocumentLoader<'a>,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
}

pub(crate) fn page_spans_and_overlays(
    document: &Document,
    number: u32,
) -> Result<(Vec<PageSpanRecord>, Vec<PageOverlayRecord>), DocsightError> {
    if number == 0 {
        return Err(DocsightError::InvalidArgument {
            message: "page numbers are 1-based".to_owned(),
        });
    }
    let target_page = document
        .page(number)
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: format!("page {number}"),
        })?;
    let spans: Vec<PageSpanRecord> = document
        .blocks_on_page(number)
        .map(|block| {
            let bbox =
                block
                    .bbox_on_page(number)
                    .ok_or_else(|| DocsightError::MalformedDocument {
                        message: format!(
                            "block {} is indexed on page {} without fragment geometry",
                            block.id, number
                        ),
                    })?;
            let text =
                block
                    .text_on_page(number)?
                    .ok_or_else(|| DocsightError::MalformedDocument {
                        message: format!(
                            "block {} is indexed on page {} without fragment text",
                            block.id, number
                        ),
                    })?;
            Ok(PageSpanRecord {
                id: block.id,
                text,
                bbox,
                reading_order: block.reading_order,
                confidence: block.confidence,
                source: block.source.path.clone(),
                continued: block.page != Some(number),
            })
        })
        .collect::<Result<_, DocsightError>>()?;
    let overlays: Vec<PageOverlayRecord> = target_page
        .overlays
        .iter()
        .map(|o| PageOverlayRecord {
            id: o.id,
            kind: o.kind,
            text: o.text.clone(),
            bbox: o.bbox,
        })
        .collect();
    Ok((spans, overlays))
}

fn page_command(args: PageCommandArgs<'_>) -> Result<(), DocsightError> {
    let source = args.loader.open_source(args.path)?;
    let document = args.loader.load(&source)?;
    let (spans, overlays) = page_spans_and_overlays(&document, args.number)?;
    let target_page = document
        .page(args.number)
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: format!("page {}", args.number),
        })?;
    let page_fidelity = docsight_core::page_fidelity(&document, Some(args.number));
    let target_page_number = target_page.number;
    let target_page_width = target_page.width_pt;
    let target_page_height = target_page.height_pt;
    let scope = continuation_scope("page", &args.number.to_string());

    if args.ndjson {
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            args.limits.clone(),
            scope.clone(),
            source.sha256().to_owned(),
            spans.len() + overlays.len(),
        )?;
        writer.write_meta(&(&source).into())?;
        if !writer.write_page_begin(args.number)? {
            writer.write_warnings(&document.warnings)?;
            writer.finish()?;
            return Ok(());
        }
        let mut items_truncated = false;
        for span in &spans {
            let value = serde_json::to_value(span).map_err(output_serialization_error)?;
            if !writer.write_item("span", &value)? {
                items_truncated = true;
                break;
            }
        }
        if !items_truncated {
            for overlay in &overlays {
                let value = serde_json::to_value(overlay).map_err(output_serialization_error)?;
                if !writer.write_item("overlay", &value)? {
                    break;
                }
            }
        }
        if !writer.write_page_end(args.number)? {
            return Err(DocsightError::MalformedDocument {
                message: "page end could not be published after page begin".to_owned(),
            });
        }
        writer.write_warnings(&document.warnings)?;
        writer.finish()?;
        return Ok(());
    }

    if args.json {
        #[derive(Clone, Serialize)]
        enum PageItem {
            Span(PageSpanRecord),
            Overlay(PageOverlayRecord),
        }
        let items: Vec<PageItem> = spans
            .iter()
            .map(|span| PageItem::Span(span.clone()))
            .chain(
                overlays
                    .iter()
                    .map(|overlay| PageItem::Overlay(overlay.clone())),
            )
            .collect();
        let envelope = apply_bounded_collection(
            &items,
            args.limits,
            &scope,
            &source,
            document.warnings,
            |bounded| {
                let bounded_spans: Vec<PageSpanRecord> = bounded
                    .iter()
                    .filter_map(|item| match item {
                        PageItem::Span(span) => Some(span.clone()),
                        PageItem::Overlay(_) => None,
                    })
                    .collect();
                let bounded_overlays: Vec<PageOverlayRecord> = bounded
                    .iter()
                    .filter_map(|item| match item {
                        PageItem::Overlay(overlay) => Some(overlay.clone()),
                        PageItem::Span(_) => None,
                    })
                    .collect();
                serde_json::to_value(PageResult {
                    number: target_page_number,
                    width_pt: target_page_width,
                    height_pt: target_page_height,
                    spans: bounded_spans,
                    overlays: bounded_overlays,
                    page_fidelity: page_fidelity.clone(),
                })
                .map_err(output_serialization_error)
            },
        )?;
        return write_envelope_mode(&envelope, args.limits.warning_mode);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(
        writer,
        "Page {}  {}x{} pt  {} spans  {} overlays",
        target_page_number,
        target_page_width,
        target_page_height,
        spans.len(),
        overlays.len()
    )
    .map_err(stdout_error)?;
    for span in &spans {
        writeln!(
            writer,
            "[{}] [{},{},{},{}] {}",
            span.id, span.bbox.x0, span.bbox.y0, span.bbox.x1, span.bbox.y1, span.text
        )
        .map_err(stdout_error)?;
    }
    for overlay in &overlays {
        let bbox_str = overlay
            .bbox
            .map(|b| format!("[{},{},{},{}]", b.x0, b.y0, b.x1, b.y1))
            .unwrap_or_else(|| "none".to_owned());
        writeln!(
            writer,
            "[{}] {:?} {} \"{}\"",
            overlay.id, overlay.kind, bbox_str, overlay.text
        )
        .map_err(stdout_error)?;
    }
    emit_warnings(&document.warnings, args.quiet, args.json_errors)
}

fn block_has_text(block: &docsight_core::Block) -> bool {
    match &block.content {
        BlockContent::Heading(h) => !h.text.trim().is_empty(),
        BlockContent::ListItem(li) => !li.text.trim().is_empty(),
        BlockContent::Paragraph(p) => !p.text.trim().is_empty(),
        BlockContent::Table(t) => table_has_non_whitespace_text(t),
        BlockContent::Figure(f) => f
            .caption
            .as_deref()
            .or(f.alt_text.as_deref())
            .is_some_and(|text| !text.trim().is_empty()),
        BlockContent::Shape(s) => s
            .label
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty()),
        BlockContent::Note(n) => !n.text.trim().is_empty(),
        BlockContent::Unknown(u) => u
            .details
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty()),
    }
}

fn block_to_text_record(block: &docsight_core::Block) -> TextRecord {
    let (kind, text) = match &block.content {
        BlockContent::Heading(h) => ("heading", h.text.clone()),
        BlockContent::ListItem(li) => ("list_item", li.text.clone()),
        BlockContent::Paragraph(p) => ("paragraph", p.text.clone()),
        BlockContent::Table(t) => ("table", table_to_tsv_string(t)),
        BlockContent::Figure(f) => (
            "figure",
            f.caption
                .clone()
                .or_else(|| f.alt_text.clone())
                .unwrap_or_default(),
        ),
        BlockContent::Shape(s) => ("shape", s.label.clone().unwrap_or_default()),
        BlockContent::Note(n) => ("note", n.text.clone()),
        BlockContent::Unknown(u) => ("unknown", u.details.clone().unwrap_or_default()),
    };
    TextRecord {
        id: block.id.to_string(),
        kind,
        text,
    }
}

pub(crate) fn text_records(document: &Document) -> Vec<TextRecord> {
    document
        .blocks
        .iter()
        .filter(|block| block_has_text(block))
        .map(block_to_text_record)
        .collect()
}

fn text_blocks_by_kind(document: &Document) -> BTreeMap<&'static str, usize> {
    let mut counts = BTreeMap::new();
    for block in &document.blocks {
        if !block_has_text(block) {
            continue;
        }
        let kind = match &block.content {
            BlockContent::Heading(_) => "heading",
            BlockContent::ListItem(_) => "list_item",
            BlockContent::Paragraph(_) => "paragraph",
            BlockContent::Table(_) => "table",
            BlockContent::Figure(_) => "figure",
            BlockContent::Shape(_) => "shape",
            BlockContent::Note(_) => "note",
            BlockContent::Unknown(_) => "unknown",
        };
        *counts.entry(kind).or_insert(0) += 1;
    }
    counts
}

fn document_text(
    path: &PathBuf,
    loader: &DocumentLoader<'_>,
    json: bool,
    ndjson: bool,
    limits: &QueryLimits,
    quiet: bool,
    json_errors: bool,
) -> Result<(), DocsightError> {
    let source = loader.open_source(path)?;
    let document = loader.load_semantic(&source)?;

    if ndjson {
        let total_items = document
            .blocks
            .iter()
            .filter(|block| block_has_text(block))
            .count();
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            limits.clone(),
            "text".into(),
            source.sha256().to_owned(),
            total_items,
        )?;
        writer.write_meta(&(&source).into())?;
        let skip_count = writer.continuation_start();
        let mut skipped = 0_usize;
        for block in &document.blocks {
            if !block_has_text(block) {
                continue;
            }
            if skipped < skip_count {
                writer.skip_item()?;
                skipped += 1;
                continue;
            }
            let record = block_to_text_record(block);
            if !writer.write_serializable_item("block", &record)? {
                break;
            }
        }
        writer.write_warnings(&document.warnings)?;
        writer.finish()?;
        return Ok(());
    }

    let blocks = text_records(&document);
    if json {
        let envelope =
            apply_bounded_collection(&blocks, limits, "text", &source, document.warnings, |b| {
                serde_json::to_value(TextResult { blocks: b }).map_err(output_serialization_error)
            })?;
        return write_envelope_mode(&envelope, limits.warning_mode);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    for block in &blocks {
        writeln!(writer, "[{}] {} {}", block.id, block.kind, block.text).map_err(stdout_error)?;
    }
    emit_warnings(&document.warnings, quiet, json_errors)
}

pub(crate) fn document_tables(document: &Document, source: &DocumentSource) -> TablesResult {
    let page_fidelity = docsight_core::page_fidelity(document, None);
    let tables: Vec<TableSummary> = document
        .tables()
        .map(|(block, table)| {
            let detector = table.detector.clone().or_else(|| {
                (source.format() == DocumentFormat::Pdf).then(|| "inferred".to_owned())
            });
            let review = detector.as_deref().is_some_and(|name| name != "structural")
                && block.confidence < 0.70;
            TableSummary {
                id: block.id.to_string(),
                page: block.page,
                rows: table.rows,
                columns: table.columns,
                confidence: Some(block.confidence),
                detector,
                review,
                source: block.source.path.clone(),
            }
        })
        .collect();
    TablesResult {
        tables,
        page_fidelity,
        geometry_status: None,
    }
}

pub(crate) fn document_tables_semantic(
    document: &Document,
    source: &DocumentSource,
) -> TablesResult {
    let mut result = document_tables(document, source);
    if source.format() == DocumentFormat::Docx {
        for table in &mut result.tables {
            table.page = None;
        }
        result.page_fidelity = PageFidelity {
            pagination: docsight_core::Pagination::Computed,
            authoritative: false,
            evidence_status: docsight_core::EvidenceStatus::EvidenceLimited,
            reason_codes: vec!["SEMANTIC_ONLY_NO_LAYOUT".to_owned()],
        };
        result.geometry_status = Some("semantic_only");
    }
    result
}

pub(crate) fn document_images(document: &Document) -> Vec<ImageRecord> {
    document
        .figures()
        .map(|(block, fig)| ImageRecord {
            id: block.id,
            alt_text: fig.alt_text.clone(),
            caption: fig.caption.clone(),
            width_pt: fig.width_pt,
            height_pt: fig.height_pt,
            page: block.page,
            resource: fig.resource_id.clone(),
        })
        .collect()
}

pub(crate) fn document_links(document: &Document) -> Vec<LinkRecord> {
    document
        .links
        .iter()
        .map(|link| LinkRecord {
            id: link.id,
            text: link.text.clone(),
            target: link.target.clone(),
            is_external: link.is_external,
            page: link.page,
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn tables(
    path: &PathBuf,
    loader: &DocumentLoader<'_>,
    json: bool,
    ndjson: bool,
    semantic_only: bool,
    limits: &QueryLimits,
    quiet: bool,
    json_errors: bool,
) -> Result<(), DocsightError> {
    let source = loader.open_source(path)?;
    let (document, tables_res) = if semantic_only {
        let document = loader.load_semantic(&source)?;
        let tables_res = document_tables_semantic(&document, &source);
        (document, tables_res)
    } else {
        let document = loader.load(&source)?;
        let tables_res = document_tables(&document, &source);
        (document, tables_res)
    };
    let page_fidelity = tables_res.page_fidelity.clone();
    let geometry_status = tables_res.geometry_status;
    let tables = tables_res.tables;

    if ndjson {
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            limits.clone(),
            "tables".into(),
            source.sha256().to_owned(),
            tables.len(),
        )?;
        writer.write_meta(&(&source).into())?;
        for tbl in &tables {
            let val = serde_json::to_value(tbl).map_err(output_serialization_error)?;
            if !writer.write_item("table", &val)? {
                break;
            }
        }
        writer.write_warnings(&document.warnings)?;
        writer.finish()?;
        return Ok(());
    }

    if json {
        let envelope = apply_bounded_collection(
            &tables,
            limits,
            "tables",
            &source,
            document.warnings,
            |tbls| {
                serde_json::to_value(TablesResult {
                    tables: tbls,
                    page_fidelity: page_fidelity.clone(),
                    geometry_status,
                })
                .map_err(output_serialization_error)
            },
        )?;
        return write_envelope_mode(&envelope, limits.warning_mode);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    if !tables.is_empty() {
        writeln!(
            writer,
            "{:<12} {:>5}  {:>6}   {:>10}  Detector",
            "ID", "Page", "Size", "Confidence"
        )
        .map_err(stdout_error)?;
        for table in &tables {
            let page_str = table
                .page
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_owned());
            let size_str = format!("{}x{}", table.rows, table.columns);
            let conf_str = table
                .confidence
                .map(|c| format!("{c:.3}"))
                .unwrap_or_else(|| "1.000".to_owned());
            let det_str = table.detector.as_deref().unwrap_or("structural");
            let review_suffix = if table.review { "  [review]" } else { "" };
            writeln!(
                writer,
                "{:<12} {:>5}  {:>6}   {:>10}  {}{}",
                table.id, page_str, size_str, conf_str, det_str, review_suffix
            )
            .map_err(stdout_error)?;
        }
    }
    emit_warnings(&document.warnings, quiet, json_errors)
}

struct TableCommandArgs<'a> {
    path: &'a PathBuf,
    loader: &'a DocumentLoader<'a>,
    object: &'a str,
    format: TableFormat,
    semantic_only: bool,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
}

struct FmtIoAdapter<'a, W: Write> {
    writer: &'a mut W,
    error: Option<io::Error>,
}

impl<W: Write> std::fmt::Write for FmtIoAdapter<'_, W> {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        if let Err(err) = self.writer.write_all(text.as_bytes()) {
            self.error = Some(err);
            return Err(std::fmt::Error);
        }
        Ok(())
    }
}

fn table(args: TableCommandArgs<'_>) -> Result<(), DocsightError> {
    let source = args.loader.open_source(args.path)?;
    let use_semantic =
        args.semantic_only || (!args.ndjson && !args.json && args.format != TableFormat::Json);
    let document = if use_semantic {
        args.loader.load_semantic(&source)?
    } else {
        args.loader.load(&source)?
    };
    let target = document
        .tables()
        .find(|(block, _)| block.id.to_string() == args.object)
        .map(|(_, table)| table)
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: args.object.to_owned(),
        })?;
    let json_semantic_only = use_semantic && source.format() == DocumentFormat::Docx;

    if args.ndjson {
        return write_single_ndjson(
            &source,
            "table",
            "table",
            &table_to_json(target, json_semantic_only)?,
            &document.warnings,
            args.limits,
        );
    }

    if args.json {
        return write_single_json(
            &source,
            &table_to_json(target, json_semantic_only)?,
            document.warnings.clone(),
            args.limits,
        );
    }

    if args.format == TableFormat::Json {
        return write_single_json(
            &source,
            &table_to_json(target, json_semantic_only)?,
            document.warnings.clone(),
            args.limits,
        );
    }

    let stdout = io::stdout();
    let mut buffered = io::BufWriter::with_capacity(64 * 1024, stdout.lock());
    let mut adapter = FmtIoAdapter {
        writer: &mut buffered,
        error: None,
    };
    let export_result = match args.format {
        TableFormat::Json => Ok(()),
        TableFormat::Markdown => write_table_markdown(target, &mut adapter),
        TableFormat::Csv => write_table_csv(target, &mut adapter),
        TableFormat::Html => write_table_html(target, &mut adapter),
        TableFormat::Tsv => write_table_tsv(target, &mut adapter),
    };
    if let Some(err) = adapter.error {
        return Err(stdout_error(err));
    }
    export_result?;
    buffered.flush().map_err(stdout_error)?;
    emit_warnings(&document.warnings, args.quiet, args.json_errors)
}

struct RenderCommandArgs<'a> {
    path: &'a PathBuf,
    password: &'a [u8],
    target: RenderTarget,
    dpi: u16,
    out: &'a Path,
    trace: Option<&'a Path>,
    command: &'a str,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
    max_document_bytes: u64,
    budget: &'a docsight_core::ResourceBudget,
}

fn render(args: RenderCommandArgs<'_>) -> Result<(), DocsightError> {
    let source = DocumentSource::open_with_limit(args.path, args.max_document_bytes)?;
    let request = RenderRequest {
        target: args.target,
        dpi: args.dpi,
    };
    let prepared =
        PreparedDocument::open_with_password_and_budget(&source, args.password, args.budget)?;
    let rendered = render_prepared(&prepared, &request, RenderOutputMode::PngAndPixels)?;
    let trace = args
        .trace
        .map(|path| {
            let trace = record_trace_prepared(
                &prepared,
                &request,
                ArtifactLimits {
                    max_document_bytes: args.max_document_bytes,
                },
            )?;
            if trace.manifest.raster.sha256 != digest_bytes(rendered.png()) {
                return Err(DocsightError::VerificationFailed {
                    message: "rendered PNG does not match its deterministic trace".to_owned(),
                });
            }
            let trace_bytes = trace.to_bytes()?;
            let output_path = path
                .to_str()
                .ok_or_else(|| DocsightError::InvalidArgument {
                    message: "trace path must be valid UTF-8 for agent output".to_owned(),
                })?
                .to_owned();
            let output = TraceOutput {
                output_path,
                output_sha256: digest_bytes(&trace_bytes),
                output_bytes: u64::try_from(trace_bytes.len()).map_err(|_| {
                    DocsightError::ResourceLimit {
                        resource: "trace artifact bytes".to_owned(),
                        limit: u64::MAX,
                    }
                })?,
                trace_schema: trace.manifest.schema.clone(),
                target: trace.manifest.target.clone(),
                display_list_sha256: trace.manifest.display_list.sha256.clone(),
                raster_sha256: trace.manifest.raster.sha256.clone(),
                decision_coverage: trace.manifest.decision_coverage.clone(),
                resource_count: trace.manifest.resources.len(),
                glyph_run_count: trace.manifest.glyph_runs.len(),
                table_sizing_decision_count: trace.manifest.table_sizing.len(),
                pagination_decision_count: trace.manifest.pagination.len(),
                display_operation_count: trace.manifest.display_list.operations.len(),
            };
            Ok((path, trace_bytes, output))
        })
        .transpose()?;
    if !args.ndjson && !args.json {
        commit_render_artifacts(args.out, rendered.png(), trace.as_ref())?;
        let stdout = io::stdout();
        let mut writer = stdout.lock();
        writeln!(
            writer,
            "Rendered page {} at {} DPI to {} ({}x{} px)",
            rendered.metadata.page,
            rendered.metadata.dpi,
            args.out.display(),
            rendered.metadata.width_px,
            rendered.metadata.height_px
        )
        .map_err(stdout_error)?;
        return emit_warnings(&rendered.warnings, args.quiet, args.json_errors);
    }
    #[derive(Serialize)]
    struct RenderResult {
        page: u32,
        dpi: u16,
        bbox: Rect,
        width_px: u32,
        height_px: u32,
        media_type: &'static str,
        output_path: String,
        output_sha256: String,
        output_bytes: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        trace: Option<TraceOutput>,
    }
    let output_path = args
        .out
        .to_str()
        .ok_or_else(|| DocsightError::InvalidArgument {
            message: "output path must be valid UTF-8 for agent output".to_owned(),
        })?
        .to_owned();
    let output_sha256 = digest_bytes(rendered.png());
    let output_bytes =
        u64::try_from(rendered.png().len()).map_err(|_| DocsightError::ResourceLimit {
            resource: "rendered artifact bytes".to_owned(),
            limit: u64::MAX,
        })?;
    let result = RenderResult {
        page: rendered.metadata.page,
        dpi: rendered.metadata.dpi,
        bbox: rendered.metadata.bbox,
        width_px: rendered.metadata.width_px,
        height_px: rendered.metadata.height_px,
        media_type: rendered.metadata.media_type,
        output_path,
        output_sha256,
        output_bytes,
        trace: trace.as_ref().map(|(_, _, output)| output.clone()),
    };
    let output = if args.ndjson {
        build_single_ndjson(
            &source,
            args.command,
            args.command,
            &result,
            &rendered.warnings,
            args.limits,
        )?
    } else {
        build_single_json(&source, &result, rendered.warnings.clone(), args.limits)?
    };
    commit_render_artifacts(args.out, rendered.png(), trace.as_ref())?;
    write_stdout_bytes(&output)
}

fn commit_render_artifacts(
    output: &Path,
    png: &[u8],
    trace: Option<&(&Path, Vec<u8>, TraceOutput)>,
) -> Result<(), DocsightError> {
    if let Some((trace_path, trace_bytes, _)) = trace {
        write_all_group(&[(output, png), (trace_path, trace_bytes.as_slice())])
    } else {
        write_all(output, png)
    }
}

#[derive(Serialize)]
struct ContactSheetResult {
    pages: Vec<u32>,
    labels: Vec<String>,
    limits: docsight_render::ContactSheetLimits,
    dpi: u16,
    columns: usize,
    rows: usize,
    width_px: u32,
    height_px: u32,
    thumbnail_max_width_px: u32,
    thumbnail_max_height_px: u32,
    media_type: &'static str,
    output_path: String,
    output_sha256: String,
    output_bytes: u64,
}

struct ContactSheetCommandArgs<'a> {
    path: &'a PathBuf,
    password: &'a [u8],
    pages: Vec<u32>,
    dpi: u16,
    out: &'a Path,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
    max_document_bytes: u64,
    budget: &'a docsight_core::ResourceBudget,
}

fn contact_sheet(args: ContactSheetCommandArgs<'_>) -> Result<(), DocsightError> {
    let source = DocumentSource::open_with_limit(args.path, args.max_document_bytes)?;
    let sheet = render_contact_sheet_with_password_and_budget(
        &source,
        &ContactSheetRequest {
            pages: args.pages,
            dpi: args.dpi,
        },
        args.password,
        args.budget,
    )?;
    let output_path = args
        .out
        .to_str()
        .ok_or_else(|| DocsightError::InvalidArgument {
            message: "output path must be valid UTF-8 for agent output".to_owned(),
        })?
        .to_owned();
    let output_bytes =
        u64::try_from(sheet.png().len()).map_err(|_| DocsightError::ResourceLimit {
            resource: "contact sheet artifact bytes".to_owned(),
            limit: u64::MAX,
        })?;
    let result = ContactSheetResult {
        pages: sheet.metadata.pages.clone(),
        labels: sheet.metadata.labels.clone(),
        limits: sheet.metadata.limits,
        dpi: sheet.metadata.dpi,
        columns: sheet.metadata.columns,
        rows: sheet.metadata.rows,
        width_px: sheet.metadata.width_px,
        height_px: sheet.metadata.height_px,
        thumbnail_max_width_px: sheet.metadata.thumbnail_max_width_px,
        thumbnail_max_height_px: sheet.metadata.thumbnail_max_height_px,
        media_type: sheet.metadata.media_type,
        output_path,
        output_sha256: digest_bytes(sheet.png()),
        output_bytes,
    };
    if !args.ndjson && !args.json {
        sheet.write(args.out)?;
        let stdout = io::stdout();
        let mut writer = stdout.lock();
        writeln!(
            writer,
            "Rendered contact sheet for pages {} at {} DPI to {} ({}x{} px)",
            result
                .pages
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(","),
            result.dpi,
            args.out.display(),
            result.width_px,
            result.height_px
        )
        .map_err(stdout_error)?;
        return emit_warnings(&sheet.warnings, args.quiet, args.json_errors);
    }
    let output = if args.ndjson {
        build_single_ndjson(
            &source,
            "contact-sheet",
            "contact-sheet",
            &result,
            &sheet.warnings,
            args.limits,
        )?
    } else {
        build_single_json(&source, &result, sheet.warnings.clone(), args.limits)?
    };
    sheet.write(args.out)?;
    write_stdout_bytes(&output)
}

#[derive(Clone, Serialize)]
struct TraceOutput {
    output_path: String,
    output_sha256: String,
    output_bytes: u64,
    trace_schema: String,
    target: TraceTarget,
    display_list_sha256: String,
    raster_sha256: String,
    decision_coverage: TraceDecisionCoverage,
    resource_count: usize,
    glyph_run_count: usize,
    table_sizing_decision_count: usize,
    pagination_decision_count: usize,
    display_operation_count: usize,
}

struct BundleArgs<'a> {
    path: &'a Path,
    password: &'a [u8],
    page: Option<u32>,
    bbox: Option<Rect>,
    object: Option<&'a str>,
    dpi: u16,
    include_crop: bool,
    out: &'a Path,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
    max_document_bytes: u64,
    budget: &'a docsight_core::ResourceBudget,
}

fn bundle(args: BundleArgs<'_>) -> Result<(), DocsightError> {
    let target = match (args.page, args.bbox, args.object) {
        (Some(page), Some(bbox), None) => RenderTarget::Region { page, bbox },
        (Some(page), None, None) => RenderTarget::Page { page },
        (None, None, Some(id)) => RenderTarget::Object { id: id.to_owned() },
        (None, None, None) => RenderTarget::Page { page: 1 },
        (None, Some(_), None) => {
            return Err(DocsightError::InvalidArgument {
                message: "--bbox requires --page for bundle".to_owned(),
            });
        }
        _ => {
            return Err(DocsightError::InvalidArgument {
                message: "cannot combine --object with --page or --bbox for bundle".to_owned(),
            });
        }
    };
    let source = DocumentSource::open_with_limit(args.path, args.max_document_bytes)?;
    let request = RenderRequest {
        target,
        dpi: args.dpi,
    };
    let proof = create_proof_bundle_with_password_and_budget(
        &source,
        &request,
        args.include_crop,
        args.password,
        ArtifactLimits {
            max_document_bytes: args.max_document_bytes,
        },
        args.budget,
    )?;
    let proof_bytes = proof.to_bytes_with_limits(ArtifactLimits {
        max_document_bytes: args.max_document_bytes,
    })?;
    let output_sha256 = digest_bytes(&proof_bytes);
    let output_bytes =
        u64::try_from(proof_bytes.len()).map_err(|_| DocsightError::ResourceLimit {
            resource: "proof bundle bytes".to_owned(),
            limit: u64::MAX,
        })?;
    let output_path = args
        .out
        .to_str()
        .ok_or_else(|| DocsightError::InvalidArgument {
            message: "bundle path must be valid UTF-8 for agent output".to_owned(),
        })?
        .to_owned();
    #[derive(Serialize)]
    struct BundleResult {
        output_path: String,
        output_sha256: String,
        output_bytes: u64,
        target: TraceTarget,
        evidence_count: usize,
        crop_included: bool,
        trace_display_list_sha256: String,
        trace_raster_sha256: String,
    }
    let result = BundleResult {
        output_path,
        output_sha256,
        output_bytes,
        target: proof.manifest.trace.target.clone(),
        evidence_count: proof.manifest.evidence.len(),
        crop_included: proof.manifest.crop.is_some(),
        trace_display_list_sha256: proof.manifest.trace.display_list.sha256.clone(),
        trace_raster_sha256: proof.manifest.trace.raster.sha256.clone(),
    };
    if !args.ndjson && !args.json {
        write_all(args.out, &proof_bytes)?;
        let stdout = io::stdout();
        let mut writer = stdout.lock();
        writeln!(
            writer,
            "Proof bundle written to {} ({})",
            args.out.display(),
            result.output_sha256
        )
        .map_err(stdout_error)?;
        writeln!(writer, "  Evidence records: {}", result.evidence_count).map_err(stdout_error)?;
        writeln!(writer, "  Crop included:    {}", result.crop_included).map_err(stdout_error)?;
        return emit_warnings(&proof.manifest.trace.warnings, args.quiet, args.json_errors);
    }
    let output = if args.ndjson {
        build_single_ndjson(
            &source,
            "bundle",
            "bundle",
            &result,
            &proof.manifest.trace.warnings,
            args.limits,
        )?
    } else {
        build_single_json(
            &source,
            &result,
            proof.manifest.trace.warnings.clone(),
            args.limits,
        )?
    };
    write_all(args.out, &proof_bytes)?;
    write_stdout_bytes(&output)
}

struct ReplayArgs<'a> {
    trace: &'a Path,
    password: &'a [u8],
    verify: bool,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
    max_document_bytes: u64,
}

fn replay(args: ReplayArgs<'_>) -> Result<(), DocsightError> {
    if !args.verify {
        return Err(DocsightError::InvalidArgument {
            message: "replay requires --verify".to_owned(),
        });
    }
    let limits = ArtifactLimits {
        max_document_bytes: args.max_document_bytes,
    };
    let trace = read_trace_with_limits(args.trace, limits)?;
    let source = trace.document_source()?;
    let verification = verify_trace_with_password(&trace, args.password, limits)?;
    #[derive(Serialize)]
    struct ReplayResult {
        trace_path: String,
        trace_schema: String,
        target: TraceTarget,
        decision_coverage: TraceDecisionCoverage,
        resource_count: usize,
        glyph_run_count: usize,
        table_sizing_decision_count: usize,
        pagination_decision_count: usize,
        display_operation_count: usize,
        verification: docsight_render::trace::ReplayVerification,
    }
    let trace_path = args
        .trace
        .to_str()
        .ok_or_else(|| DocsightError::InvalidArgument {
            message: "trace path must be valid UTF-8 for agent output".to_owned(),
        })?
        .to_owned();
    let result = ReplayResult {
        trace_path,
        trace_schema: trace.manifest.schema.clone(),
        target: trace.manifest.target.clone(),
        decision_coverage: trace.manifest.decision_coverage.clone(),
        resource_count: trace.manifest.resources.len(),
        glyph_run_count: trace.manifest.glyph_runs.len(),
        table_sizing_decision_count: trace.manifest.table_sizing.len(),
        pagination_decision_count: trace.manifest.pagination.len(),
        display_operation_count: trace.manifest.display_list.operations.len(),
        verification,
    };
    if args.ndjson {
        return write_single_ndjson(
            &source,
            "replay",
            "replay",
            &result,
            &trace.manifest.warnings,
            args.limits,
        );
    }
    if args.json {
        return write_single_json(
            &source,
            &result,
            trace.manifest.warnings.clone(),
            args.limits,
        );
    }
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(
        writer,
        "Trace replay verified: {}",
        result.verification.trace_sha256
    )
    .map_err(stdout_error)?;
    emit_warnings(&trace.manifest.warnings, args.quiet, args.json_errors)
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct VerifyResult {
    pub(crate) bundle_name: String,
    pub(crate) verification: ProofVerification,
}

pub(crate) fn proof_bundle_name(path: &Path) -> Result<String, DocsightError> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .ok_or_else(|| DocsightError::InvalidArgument {
            message: "bundle path must end in a valid UTF-8 file name for agent output".to_owned(),
        })
}

struct VerifyArgs<'a> {
    bundle: &'a Path,
    password: &'a [u8],
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
    max_document_bytes: u64,
    budget: &'a docsight_core::ResourceBudget,
}

fn verify(args: VerifyArgs<'_>) -> Result<(), DocsightError> {
    let limits = ArtifactLimits {
        max_document_bytes: args.max_document_bytes,
    };
    let bundle = read_proof_bundle_with_limits(args.bundle, limits)?;
    let source = bundle.document_source()?;
    let verification =
        verify_proof_bundle_with_password_and_budget(&bundle, args.password, limits, args.budget)?;
    let bundle_name = proof_bundle_name(args.bundle)?;
    let result = VerifyResult {
        bundle_name,
        verification,
    };
    if args.ndjson {
        return write_single_ndjson(
            &source,
            "verify",
            "verify",
            &result,
            &bundle.manifest.trace.warnings,
            args.limits,
        );
    }
    if args.json {
        return write_single_json(
            &source,
            &result,
            bundle.manifest.trace.warnings.clone(),
            args.limits,
        );
    }
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(
        writer,
        "Proof bundle verified: {}",
        result.verification.bundle_sha256
    )
    .map_err(stdout_error)?;
    emit_warnings(
        &bundle.manifest.trace.warnings,
        args.quiet,
        args.json_errors,
    )
}

#[allow(clippy::too_many_arguments)]
fn images(
    path: &PathBuf,
    loader: &DocumentLoader<'_>,
    json: bool,
    ndjson: bool,
    semantic_only: bool,
    limits: &QueryLimits,
    quiet: bool,
    json_errors: bool,
) -> Result<(), DocsightError> {
    let source = loader.open_source(path)?;
    let document = if semantic_only {
        loader.load_semantic(&source)?
    } else {
        loader.load(&source)?
    };
    let geometry_status =
        (semantic_only && source.format() == DocumentFormat::Docx).then_some("semantic_only");
    let images = document_images(&document);

    if ndjson {
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            limits.clone(),
            "images".into(),
            source.sha256().to_owned(),
            images.len(),
        )?;
        writer.write_meta(&(&source).into())?;
        for img in &images {
            let val = serde_json::to_value(img).map_err(output_serialization_error)?;
            if !writer.write_item("image", &val)? {
                break;
            }
        }
        writer.write_warnings(&document.warnings)?;
        writer.finish()?;
        return Ok(());
    }

    if json {
        let envelope = apply_bounded_collection(
            &images,
            limits,
            "images",
            &source,
            document.warnings,
            |imgs| {
                serde_json::to_value(ImagesResult {
                    images: imgs,
                    geometry_status,
                })
                .map_err(output_serialization_error)
            },
        )?;
        return write_envelope_mode(&envelope, limits.warning_mode);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "Images: {}", images.len()).map_err(stdout_error)?;
    for img in &images {
        let page_str = img
            .page
            .map(|p| format!("p.{p}"))
            .unwrap_or_else(|| "unplaced".to_owned());
        let dims = match (img.width_pt, img.height_pt) {
            (Some(w), Some(h)) => format!("{w:.1}x{h:.1} pt"),
            _ => "unknown size".to_owned(),
        };
        let label = img
            .alt_text
            .as_deref()
            .or(img.caption.as_deref())
            .unwrap_or("");
        writeln!(writer, "[{}] {} {} \"{}\"", img.id, page_str, dims, label)
            .map_err(stdout_error)?;
    }
    emit_warnings(&document.warnings, quiet, json_errors)
}

#[allow(clippy::too_many_arguments)]
fn links(
    path: &PathBuf,
    loader: &DocumentLoader<'_>,
    json: bool,
    ndjson: bool,
    semantic_only: bool,
    limits: &QueryLimits,
    quiet: bool,
    json_errors: bool,
) -> Result<(), DocsightError> {
    let source = loader.open_source(path)?;
    let document = if semantic_only {
        loader.load_semantic(&source)?
    } else {
        loader.load(&source)?
    };
    let geometry_status =
        (semantic_only && source.format() == DocumentFormat::Docx).then_some("semantic_only");
    let links = document_links(&document);

    if ndjson {
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            limits.clone(),
            "links".into(),
            source.sha256().to_owned(),
            links.len(),
        )?;
        writer.write_meta(&(&source).into())?;
        for link in &links {
            let val = serde_json::to_value(link).map_err(output_serialization_error)?;
            if !writer.write_item("link", &val)? {
                break;
            }
        }
        writer.write_warnings(&document.warnings)?;
        writer.finish()?;
        return Ok(());
    }

    if json {
        let envelope = apply_bounded_collection(
            &links,
            limits,
            "links",
            &source,
            document.warnings,
            |lnks| {
                serde_json::to_value(LinksResult {
                    links: lnks,
                    geometry_status,
                })
                .map_err(output_serialization_error)
            },
        )?;
        return write_envelope_mode(&envelope, limits.warning_mode);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "Links: {}", links.len()).map_err(stdout_error)?;
    for link in &links {
        let page_str = link
            .page
            .map(|p| format!("p.{p}"))
            .unwrap_or_else(|| "unplaced".to_owned());
        let kind_str = if link.is_external { "EXT" } else { "INT" };
        writeln!(
            writer,
            "[{}] {} [{}] \"{}\" -> {}",
            link.id, page_str, kind_str, link.text, link.target
        )
        .map_err(stdout_error)?;
    }
    emit_warnings(&document.warnings, quiet, json_errors)
}

fn write_single_json<T: Serialize>(
    source: &DocumentSource,
    result: &T,
    warnings: Vec<Diagnostic>,
    limits: &QueryLimits,
) -> Result<(), DocsightError> {
    let bytes = build_single_json(source, result, warnings, limits)?;
    write_stdout_bytes(&bytes)
}

fn build_single_json<T: Serialize>(
    source: &DocumentSource,
    result: &T,
    warnings: Vec<Diagnostic>,
    limits: &QueryLimits,
) -> Result<Vec<u8>, DocsightError> {
    let mut val = serde_json::to_value(result).map_err(output_serialization_error)?;
    let mut text_truncated = false;
    if let Some(text_limit) = limits.text_limit {
        text_truncated = truncate_json_text_fields(&mut val, text_limit);
    }
    if let Some(ref select) = limits.select {
        validate_projection(&val, select)?;
        val = project_json(&val, select);
    }
    build_single_envelope_bytes(source, &val, &warnings, text_truncated, limits)
}

fn write_single_ndjson<T: Serialize>(
    source: &DocumentSource,
    command: &str,
    item_type: &str,
    result: &T,
    warnings: &[Diagnostic],
    limits: &QueryLimits,
) -> Result<(), DocsightError> {
    let bytes = build_single_ndjson(source, command, item_type, result, warnings, limits)?;
    write_stdout_bytes(&bytes)
}

fn build_single_ndjson<T: Serialize>(
    source: &DocumentSource,
    command: &str,
    item_type: &str,
    result: &T,
    warnings: &[Diagnostic],
    limits: &QueryLimits,
) -> Result<Vec<u8>, DocsightError> {
    let mut bytes = Vec::new();
    let mut writer = NdjsonWriter::new(
        &mut bytes,
        limits.clone(),
        command.to_owned(),
        source.sha256().to_owned(),
        1,
    )?;
    writer.write_meta(&source.into())?;
    let value = serde_json::to_value(result).map_err(output_serialization_error)?;
    writer.write_item(item_type, &value)?;
    writer.write_warnings(warnings)?;
    writer.finish()?;
    Ok(bytes)
}

fn write_envelope_mode<T: Serialize>(
    envelope: &AgentEnvelope<T>,
    mode: WarningMode,
) -> Result<(), DocsightError> {
    let mut bytes = encode_envelope(envelope, mode)?;
    bytes.push(b'\n');
    write_stdout_bytes(&bytes)
}

fn write_stdout_bytes(bytes: &[u8]) -> Result<(), DocsightError> {
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writer
        .write_all(bytes)
        .and_then(|_| writer.flush())
        .map_err(stdout_error)
}

fn emit_warnings(
    warnings: &[Diagnostic],
    quiet: bool,
    json_errors: bool,
) -> Result<(), DocsightError> {
    if quiet {
        return Ok(());
    }
    let stderr = io::stderr();
    let mut writer = stderr.lock();
    for warning in &docsight_agent::consolidate_warnings(warnings.to_vec()) {
        if json_errors {
            let val = serde_json::json!({
                "schema": docsight_agent::AGENT_SCHEMA,
                "warning": warning,
            });
            let line = serde_json::to_string(&val).map_err(output_serialization_error)?;
            writeln!(writer, "{line}").map_err(stderr_error)?;
        } else if let Some(occurrences) = warning.occurrences {
            writeln!(
                writer,
                "{}: {} ({occurrences} occurrences)",
                warning.code, warning.message
            )
            .map_err(stderr_error)?;
        } else {
            writeln!(writer, "{}: {}", warning.code, warning.message).map_err(stderr_error)?;
        }
    }
    Ok(())
}

fn emit_error(error: &DocsightError, json: bool, agent: bool) -> io::Result<()> {
    let stderr = io::stderr();
    let mut writer = stderr.lock();
    if agent {
        let envelope = AgentErrorEnvelope::from_error(error);
        serde_json::to_writer(&mut writer, &envelope).map_err(io::Error::other)?;
        writer.write_all(b"\n")?;
        writer.flush()
    } else if json {
        let diagnostic = error.diagnostic();
        serde_json::to_writer(&mut writer, &diagnostic).map_err(io::Error::other)?;
        writer.write_all(b"\n")?;
        writer.flush()
    } else {
        let diagnostic = error.diagnostic();
        writeln!(writer, "{}: {}", diagnostic.code, diagnostic.message)
    }
}

fn output_serialization_error(source: serde_json::Error) -> DocsightError {
    DocsightError::Io {
        path: PathBuf::from("<stdout>"),
        source: io::Error::other(source),
    }
}

pub(crate) fn digest_bytes(bytes: &[u8]) -> String {
    let digest = sha2::Sha256::digest(bytes);
    let mut output = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn stdout_error(source: io::Error) -> DocsightError {
    DocsightError::Io {
        path: PathBuf::from("<stdout>"),
        source,
    }
}

fn stderr_error(source: io::Error) -> DocsightError {
    DocsightError::Io {
        path: PathBuf::from("<stderr>"),
        source,
    }
}

fn parse_byte_budget(raw: &str) -> Result<usize, String> {
    let value = parse_u64_byte_budget(raw)?;
    usize::try_from(value).map_err(|_| "byte budget is out of range".to_owned())
}

fn parse_u64_byte_budget(raw: &str) -> Result<u64, String> {
    if raw.is_empty() || raw.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return Err(
            "byte budget must be a positive integer with optional b, kb or mb suffix".to_owned(),
        );
    }
    let digit_count = raw.bytes().take_while(u8::is_ascii_digit).count();
    if digit_count == 0 {
        return Err("byte budget must start with a positive integer".to_owned());
    }
    let (digits, suffix) = raw.split_at(digit_count);
    let value = digits
        .parse::<u64>()
        .map_err(|_| "byte budget integer is out of range".to_owned())?;
    if value == 0 {
        return Err("byte budget must be greater than zero".to_owned());
    }
    let multiplier = match suffix.to_ascii_lowercase().as_str() {
        "" | "b" => 1_u64,
        "kb" => 1024_u64,
        "mb" => 1024_u64
            .checked_mul(1024)
            .ok_or_else(|| "byte budget multiplier overflowed".to_owned())?,
        _ => return Err("byte budget suffix must be b, kb or mb".to_owned()),
    };
    value
        .checked_mul(multiplier)
        .ok_or_else(|| "byte budget is out of range".to_owned())
}

pub(crate) fn parse_bbox(raw: &str) -> Result<Rect, String> {
    let values = raw
        .split(',')
        .map(str::trim)
        .map(|value| {
            value
                .parse::<f32>()
                .map_err(|error| format!("invalid coordinate '{value}': {error}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if values.len() != 4 {
        return Err(format!(
            "bounding box expects 4 comma-separated numbers, got {}",
            values.len()
        ));
    }
    Rect::new(values[0], values[1], values[2], values[3]).map_err(|error| error.to_string())
}

pub(crate) fn parse_page_range(raw: &str) -> Result<PageRange, String> {
    let (start, end) = match raw.split_once("..") {
        Some((start, end)) => (start, end),
        None => (raw, raw),
    };
    let start = start
        .parse::<u32>()
        .map_err(|_| "page range start must be a positive integer".to_owned())?;
    let end = end
        .parse::<u32>()
        .map_err(|_| "page range end must be a positive integer".to_owned())?;
    PageRange::new(start, end).map_err(|error| error.to_string())
}

pub(crate) fn parse_contact_sheet_pages(raw: &str, max_pages: usize) -> Result<Vec<u32>, String> {
    let mut pages = Vec::new();
    for item in raw.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return Err("contact sheet page selection contains an empty item".to_owned());
        }
        let (start, end) = match item.split_once("..") {
            Some((start, end)) => (start, end),
            None => item
                .split_once('-')
                .map_or((item, item), |(start, end)| (start, end)),
        };
        let start = start
            .parse::<u32>()
            .map_err(|_| "contact sheet page range start must be a positive integer".to_owned())?;
        let end = end
            .parse::<u32>()
            .map_err(|_| "contact sheet page range end must be a positive integer".to_owned())?;
        if start == 0 || end == 0 || start > end {
            return Err(
                "contact sheet page ranges must use 1-based inclusive pages with start not after end"
                    .to_owned(),
            );
        }
        let count = u64::from(end) - u64::from(start) + 1;
        let current_count = u64::try_from(pages.len())
            .map_err(|_| "contact sheet page selection is too large".to_owned())?;
        let next_count = current_count
            .checked_add(count)
            .ok_or_else(|| "contact sheet page selection is too large".to_owned())?;
        if next_count > max_pages as u64 {
            return Err(format!("contact sheet accepts at most {max_pages} pages"));
        }
        for page in start..=end {
            pages.push(page);
        }
    }
    if pages.is_empty() {
        return Err("contact sheet requires at least one page".to_owned());
    }
    Ok(pages)
}

fn format_scope_with_digest(command: &str, digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(command.len() + 1 + 16);
    output.push_str(command);
    output.push('_');
    for &byte in digest.iter().take(8) {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn continuation_scope(command: &str, parameter: &str) -> String {
    let digest = sha2::Sha256::digest(parameter.as_bytes());
    format_scope_with_digest(command, &digest)
}

struct ScopeHasher {
    hasher: sha2::Sha256,
}

impl ScopeHasher {
    fn new(command: &str) -> Self {
        let mut hasher = sha2::Sha256::new();
        hasher.update(b"docsight.scope.v1\0");
        hasher.update((command.len() as u64).to_le_bytes());
        hasher.update(command.as_bytes());
        Self { hasher }
    }

    fn str(&mut self, value: &str) {
        self.hasher.update([0x01]);
        self.hasher.update((value.len() as u64).to_le_bytes());
        self.hasher.update(value.as_bytes());
    }

    fn bool(&mut self, value: bool) {
        self.hasher.update([0x02, u8::from(value)]);
    }

    fn u8(&mut self, value: u8) {
        self.hasher.update([0x03, value]);
    }

    fn u32(&mut self, value: u32) {
        self.hasher.update([0x04]);
        self.hasher.update(value.to_le_bytes());
    }

    fn f32(&mut self, value: f32) {
        let canonical = if value == 0.0 { 0.0_f32 } else { value };
        self.hasher.update([0x05]);
        self.hasher.update(canonical.to_le_bytes());
    }

    fn count(&mut self, count: usize) {
        self.hasher.update([0x06]);
        self.hasher.update((count as u64).to_le_bytes());
    }

    fn tag_none(&mut self) {
        self.hasher.update([0x00]);
    }

    fn tag_some(&mut self) {
        self.hasher.update([0x07]);
    }

    fn finish(self, command: &str) -> String {
        let digest = self.hasher.finalize();
        format_scope_with_digest(command, &digest)
    }
}

fn find_mode_tag(mode: FindMode) -> u8 {
    match mode {
        FindMode::Literal => 0,
        FindMode::Regex => 1,
    }
}

fn find_kind_tag(kind: FindObjectKind) -> u8 {
    match kind {
        FindObjectKind::Paragraph => 0,
        FindObjectKind::Heading => 1,
        FindObjectKind::ListItem => 2,
        FindObjectKind::Table => 3,
        FindObjectKind::Figure => 4,
        FindObjectKind::Shape => 5,
        FindObjectKind::Note => 6,
        FindObjectKind::Unknown => 7,
        FindObjectKind::TableCell => 8,
        FindObjectKind::Header => 9,
        FindObjectKind::Footer => 10,
        FindObjectKind::Watermark => 11,
        FindObjectKind::CommentMarker => 12,
        FindObjectKind::Annotation => 13,
        FindObjectKind::Hyperlink => 14,
    }
}

fn find_continuation_scope(request: &FindRequest) -> String {
    let mut hasher = ScopeHasher::new("find");
    hasher.str(&request.pattern);
    hasher.u8(find_mode_tag(request.mode));
    hasher.bool(request.ignore_case);
    hasher.count(request.kinds.len());
    for &kind in &request.kinds {
        hasher.u8(find_kind_tag(kind));
    }
    match request.pages {
        Some((start, end)) => {
            hasher.tag_some();
            hasher.u32(start);
            hasher.u32(end);
        }
        None => hasher.tag_none(),
    }
    match request.region {
        Some(region) => {
            hasher.tag_some();
            hasher.f32(region.x0);
            hasher.f32(region.y0);
            hasher.f32(region.x1);
            hasher.f32(region.y1);
        }
        None => hasher.tag_none(),
    }
    hasher.finish("find")
}

fn coverage_continuation_scope(page: Option<u32>, regions: bool) -> String {
    let mut hasher = ScopeHasher::new("coverage");
    match page {
        Some(number) => {
            hasher.tag_some();
            hasher.u32(number);
        }
        None => hasher.tag_none(),
    }
    hasher.bool(regions);
    hasher.finish("coverage")
}

struct FindArgs<'a> {
    path: &'a Path,
    loader: &'a DocumentLoader<'a>,
    pattern: &'a str,
    regex: bool,
    ignore_case: bool,
    kinds: &'a [FindKindArg],
    pages: Option<PageRange>,
    bbox: Option<Rect>,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
}

#[derive(Clone, Debug, Serialize)]
struct FindNdjsonSummary {
    pattern: String,
    mode: FindMode,
    ignore_case: bool,
    total_matches: usize,
    searched_objects: usize,
    geometry_unavailable_matches: usize,
}

fn find_command(args: FindArgs<'_>) -> Result<(), DocsightError> {
    let source = args.loader.open_source(args.path)?;
    let (document, search_index) = args.loader.load_with_search_index(&source)?;
    let request = FindRequest {
        pattern: args.pattern.to_owned(),
        mode: if args.regex {
            FindMode::Regex
        } else {
            FindMode::Literal
        },
        ignore_case: args.ignore_case,
        kinds: args.kinds.iter().map(|kind| kind.to_find_kind()).collect(),
        pages: args.pages.map(|range| (range.start, range.end)),
        region: args.bbox,
    };
    let scope = find_continuation_scope(&request);
    let limits = bounded_machine_limits(args.limits, DEFAULT_QUERY_ITEMS);

    if args.ndjson {
        let max_matches = args.loader.budget().max_find_matches;
        let summary = match search_index.as_ref() {
            Some(index) => {
                find_summary_with_index_with_limit(&document, &request, index, max_matches)?
            }
            None => find_summary_with_limit(&document, &request, max_matches)?,
        };
        let warnings = document.warnings.clone();
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            limits.clone(),
            scope,
            source.sha256().to_owned(),
            1 + summary.total_matches,
        )?;
        writer.write_meta(&(&source).into())?;
        let skip_matches = if writer.continuation_start() == 0 {
            let summary_record = FindNdjsonSummary {
                pattern: summary.pattern,
                mode: summary.mode,
                ignore_case: summary.ignore_case,
                total_matches: summary.total_matches,
                searched_objects: summary.searched_objects,
                geometry_unavailable_matches: summary.geometry_unavailable_matches,
            };
            if !writer.write_serializable_item("find.summary", &summary_record)? {
                writer.write_warnings(&warnings)?;
                writer.finish()?;
                return Ok(());
            }
            0
        } else {
            writer.skip_item()?;
            let skip_matches = writer.continuation_start() - 1;
            for _ in 0..skip_matches {
                writer.skip_item()?;
            }
            skip_matches
        };
        let on_match = |matched| writer.write_serializable_item("find.match", &matched);
        match search_index.as_ref() {
            Some(index) => {
                find_with_index_streaming_with_limit(
                    &document,
                    &request,
                    index,
                    skip_matches,
                    max_matches,
                    on_match,
                )?;
            }
            None => {
                find_streaming_with_limit(
                    &document,
                    &request,
                    skip_matches,
                    max_matches,
                    on_match,
                )?;
            }
        }
        writer.write_warnings(&warnings)?;
        writer.finish()?;
        return Ok(());
    }

    let bounded_matches = Some(args.loader.budget().bounded_find_matches());
    let result = match search_index.as_ref() {
        Some(index) => find_with_index_and_limit(&document, &request, index, bounded_matches)?,
        None => find_with_limit(&document, &request, bounded_matches)?,
    };
    let warnings = document.warnings;

    if args.json {
        let FindResult {
            pattern,
            mode,
            ignore_case,
            total_matches,
            searched_objects,
            geometry_unavailable_matches,
            matches,
        } = result;
        let envelope =
            apply_bounded_collection(&matches, &limits, &scope, &source, warnings, |returned| {
                serde_json::to_value(FindResult {
                    pattern: pattern.clone(),
                    mode,
                    ignore_case,
                    total_matches,
                    searched_objects,
                    geometry_unavailable_matches,
                    matches: returned,
                })
                .map_err(output_serialization_error)
            })?;
        return write_envelope_mode(&envelope, args.limits.warning_mode);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(
        writer,
        "Find {:?} ({:?}{}): {} matches in {} objects",
        result.pattern,
        result.mode,
        if result.ignore_case {
            ", ignore case"
        } else {
            ""
        },
        result.total_matches,
        result.searched_objects
    )
    .map_err(stdout_error)?;
    for found in &result.matches {
        let page = found
            .page
            .map(|page| page.to_string())
            .unwrap_or_else(|| "unplaced".to_owned());
        writeln!(
            writer,
            "[{}] {:?} page {}: ...{}[{}]{}...",
            found.object_id,
            found.kind,
            page,
            found.context_before,
            found.matched.text,
            found.context_after
        )
        .map_err(stdout_error)?;
    }
    emit_warnings(&warnings, args.quiet, args.json_errors)
}

struct QueryArgs<'a> {
    path: &'a Path,
    loader: &'a DocumentLoader<'a>,
    expression: &'a str,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
}

fn query(args: QueryArgs<'_>) -> Result<(), DocsightError> {
    let source = args.loader.open_source(args.path)?;
    let (document, spatial_index) = args.loader.load_with_spatial_index(&source)?;
    let execution = match spatial_index.as_ref() {
        Some(index) => execute_spatial_query_with_index(&document, args.expression, index)?,
        None => execute_spatial_query(&document, args.expression)?,
    };
    let mut warnings = document.warnings;
    warnings.extend(execution.warnings);
    let result = execution.result;
    let scope = continuation_scope("query", args.expression);
    let limits = bounded_machine_limits(args.limits, DEFAULT_QUERY_ITEMS);

    if args.ndjson {
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            limits.clone(),
            scope,
            source.sha256().to_owned(),
            1 + result.matches.len(),
        )?;
        writer.write_meta(&(&source).into())?;
        let summary = serde_json::to_value(QueryNdjsonSummary {
            query: result.query.clone(),
            total_matches: result.total_matches,
            geometry_unavailable_objects: result.geometry_unavailable_objects,
        })
        .map_err(output_serialization_error)?;
        if !writer.write_item("query.summary", &summary)? {
            writer.write_warnings(&warnings)?;
            writer.finish()?;
            return Ok(());
        }
        {
            for item in &result.matches {
                let item = serde_json::to_value(item).map_err(output_serialization_error)?;
                if !writer.write_item("query.match", &item)? {
                    break;
                }
            }
        }
        writer.write_warnings(&warnings)?;
        writer.finish()?;
        return Ok(());
    }

    if args.json {
        let total_matches = result.total_matches;
        let geometry_unavailable_objects = result.geometry_unavailable_objects;
        let query = result.query.clone();
        let envelope = apply_bounded_collection(
            &result.matches,
            &limits,
            &scope,
            &source,
            warnings,
            |matches| {
                serde_json::to_value(SpatialQueryResult {
                    query: query.clone(),
                    total_matches,
                    geometry_unavailable_objects,
                    matches,
                })
                .map_err(output_serialization_error)
            },
        )?;
        return write_envelope_mode(&envelope, args.limits.warning_mode);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "Query: {}", result.query).map_err(stdout_error)?;
    writeln!(writer, "Matches: {}", result.total_matches).map_err(stdout_error)?;
    for item in &result.matches {
        let page = item
            .object
            .page
            .map(|page| page.to_string())
            .unwrap_or_else(|| "unplaced".to_owned());
        let relation = item
            .relation
            .as_ref()
            .map(|relation| {
                format!(
                    " {:?} {} ({:.3} pt)",
                    relation.kind, relation.anchor, relation.distance_pt
                )
            })
            .unwrap_or_default();
        writeln!(
            writer,
            "[{}] {:?} page {}{}",
            item.object.id, item.object.kind, page, relation
        )
        .map_err(stdout_error)?;
    }
    emit_warnings(&warnings, args.quiet, args.json_errors)
}

struct OverviewArgs<'a> {
    path: &'a Path,
    loader: &'a DocumentLoader<'a>,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
}

fn overview(args: OverviewArgs<'_>) -> Result<(), DocsightError> {
    let source = args.loader.open_source(args.path)?;
    let document = args.loader.load(&source)?;
    let result = document_overview(&document)?;
    let limits = bounded_machine_limits(args.limits, DEFAULT_VIEWPORT_ITEMS);

    if args.ndjson {
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            limits.clone(),
            "overview".to_owned(),
            source.sha256().to_owned(),
            1 + result.landmarks.len(),
        )?;
        writer.write_meta(&(&source).into())?;
        let summary = serde_json::to_value(OverviewNdjsonSummary {
            format: result.format,
            page_count: result.page_count,
            counts: result.counts.clone(),
            total_landmarks: result.total_landmarks,
        })
        .map_err(output_serialization_error)?;
        if !writer.write_item("overview.summary", &summary)? {
            writer.write_warnings(&document.warnings)?;
            writer.finish()?;
            return Ok(());
        }
        {
            for landmark in &result.landmarks {
                let item = serde_json::to_value(landmark).map_err(output_serialization_error)?;
                if !writer.write_item("overview.landmark", &item)? {
                    break;
                }
            }
        }
        writer.write_warnings(&document.warnings)?;
        writer.finish()?;
        return Ok(());
    }

    if args.json {
        let format = result.format;
        let page_count = result.page_count;
        let counts = result.counts.clone();
        let total_landmarks = result.total_landmarks;
        let envelope = apply_bounded_collection(
            &result.landmarks,
            &limits,
            "overview",
            &source,
            document.warnings,
            |landmarks| {
                serde_json::to_value(docsight_search::OverviewResult {
                    format,
                    page_count,
                    counts: counts.clone(),
                    total_landmarks,
                    landmarks,
                })
                .map_err(output_serialization_error)
            },
        )?;
        return write_envelope_mode(&envelope, args.limits.warning_mode);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "{} pages", result.page_count).map_err(stdout_error)?;
    writeln!(writer, "{} landmarks", result.total_landmarks).map_err(stdout_error)?;
    for landmark in &result.landmarks {
        let page = landmark
            .page
            .map(|page| page.to_string())
            .unwrap_or_else(|| "unplaced".to_owned());
        writeln!(
            writer,
            "[{}] {:?} page {}",
            landmark.id, landmark.kind, page
        )
        .map_err(stdout_error)?;
    }
    emit_warnings(&document.warnings, args.quiet, args.json_errors)
}

struct FocusArgs<'a> {
    path: &'a Path,
    loader: &'a DocumentLoader<'a>,
    target: Option<&'a str>,
    pages: Option<PageRange>,
    related: bool,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
}

fn focus(args: FocusArgs<'_>) -> Result<(), DocsightError> {
    let source = args.loader.open_source(args.path)?;
    let document = args.loader.load(&source)?;
    let (result, scope) = match (args.target, args.pages) {
        (Some(target), None) => {
            let result = focus_object(&document, target, args.related)?;
            let scope = if args.related {
                continuation_scope("focus", &format!("{target}|related=true"))
            } else {
                continuation_scope("focus", target)
            };
            (result, scope)
        }
        (None, Some(pages)) if !args.related => (
            focus_pages(&document, pages)?,
            continuation_scope("focus", &format!("{}..{}", pages.start, pages.end)),
        ),
        (None, Some(_)) => {
            return Err(DocsightError::InvalidArgument {
                message: "--related requires an object target, not --pages".to_owned(),
            });
        }
        (Some(_), Some(_)) => {
            return Err(DocsightError::InvalidArgument {
                message: "focus accepts either an object target or --pages, not both".to_owned(),
            });
        }
        (None, None) => {
            return Err(DocsightError::InvalidArgument {
                message: "focus requires an object target or --pages <start..end>".to_owned(),
            });
        }
    };
    let limits = bounded_machine_limits(args.limits, DEFAULT_VIEWPORT_ITEMS);

    if args.ndjson {
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            limits.clone(),
            scope,
            source.sha256().to_owned(),
            1 + result.objects.len() + result.visual_references.len(),
        )?;
        writer.write_meta(&(&source).into())?;
        let summary = serde_json::to_value(FocusNdjsonSummary {
            target: result.target.clone(),
            scope_pages: result.scope_pages.clone(),
            total_objects: result.total_objects,
        })
        .map_err(output_serialization_error)?;
        if !writer.write_item("focus.summary", &summary)? {
            writer.write_warnings(&document.warnings)?;
            writer.finish()?;
            return Ok(());
        }
        {
            for item in &result.objects {
                let item = serde_json::to_value(item).map_err(output_serialization_error)?;
                if !writer.write_item("focus.object", &item)? {
                    break;
                }
            }
            for item in &result.visual_references {
                let item = serde_json::to_value(item).map_err(output_serialization_error)?;
                if !writer.write_item("focus.visual_reference", &item)? {
                    break;
                }
            }
        }
        writer.write_warnings(&document.warnings)?;
        writer.finish()?;
        return Ok(());
    }

    if args.json {
        let target = result.target.clone();
        let scope_pages = result.scope_pages.clone();
        let total_objects = result.total_objects;
        let visual_references = result.visual_references.clone();
        let envelope = apply_bounded_collection(
            &result.objects,
            &limits,
            &scope,
            &source,
            document.warnings,
            |objects| {
                serde_json::to_value(SemanticViewport {
                    target: target.clone(),
                    scope_pages: scope_pages.clone(),
                    total_objects,
                    objects,
                    visual_references: visual_references.clone(),
                })
                .map_err(output_serialization_error)
            },
        )?;
        return write_envelope_mode(&envelope, args.limits.warning_mode);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "Focus: {:?}", result.target).map_err(stdout_error)?;
    writeln!(writer, "Pages: {:?}", result.scope_pages).map_err(stdout_error)?;
    for item in &result.objects {
        let roles = item
            .relationships
            .iter()
            .map(|relationship| format!("{:?}", relationship.role))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            writer,
            "[{}] {:?}: {}",
            item.object.id, item.object.kind, roles
        )
        .map_err(stdout_error)?;
    }
    emit_warnings(&document.warnings, args.quiet, args.json_errors)
}

struct PeekArgs<'a> {
    path: &'a Path,
    loader: &'a DocumentLoader<'a>,
    page: Option<u32>,
    pages: Option<PageRange>,
    object: Option<&'a str>,
    section: Option<u32>,
    related: bool,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
}

fn peek(args: PeekArgs<'_>) -> Result<(), DocsightError> {
    let source = args.loader.open_source(args.path)?;
    let document = args.loader.load(&source)?;
    let target_count = [
        args.page.is_some(),
        args.pages.is_some(),
        args.object.is_some(),
        args.section.is_some(),
    ]
    .into_iter()
    .filter(|present| *present)
    .count();
    if target_count != 1 {
        return Err(DocsightError::InvalidArgument {
            message: "peek requires exactly one of --page, --pages, --object or --section"
                .to_owned(),
        });
    }
    if args.related && args.object.is_none() {
        return Err(DocsightError::InvalidArgument {
            message: "peek --related requires --object".to_owned(),
        });
    }
    let result = match (args.page, args.pages, args.object, args.section) {
        (Some(page), None, None, None) => peek_pages(&document, PageRange::new(page, page)?)?,
        (None, Some(pages), None, None) => peek_pages(&document, pages)?,
        (None, None, Some(object), None) => peek_object(&document, object, args.related)?,
        (None, None, None, Some(section)) => peek_section(&document, section)?,
        _ => {
            return Err(DocsightError::InvalidArgument {
                message: "peek target combination is invalid".to_owned(),
            });
        }
    };
    let target_scope = serde_json::to_string(&result.target).map_err(output_serialization_error)?;
    let scope = if args.related {
        continuation_scope("peek", &format!("{target_scope}|related=true"))
    } else {
        continuation_scope("peek", &target_scope)
    };
    let limits = bounded_machine_limits(args.limits, DEFAULT_PEEK_ITEMS);

    if args.ndjson {
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            limits.clone(),
            scope,
            source.sha256().to_owned(),
            1 + result.objects.len(),
        )?;
        writer.write_meta(&(&source).into())?;
        let summary = serde_json::to_value(PeekNdjsonSummary {
            target: result.target.clone(),
            scope_pages: result.scope_pages.clone(),
            total_objects: result.total_objects,
        })
        .map_err(output_serialization_error)?;
        if !writer.write_item("peek.summary", &summary)? {
            writer.write_warnings(&document.warnings)?;
            writer.finish()?;
            return Ok(());
        }
        for object in &result.objects {
            let value = serde_json::to_value(object).map_err(output_serialization_error)?;
            if !writer.write_item("peek.object", &value)? {
                break;
            }
        }
        writer.write_warnings(&document.warnings)?;
        writer.finish()?;
        return Ok(());
    }

    if args.json {
        let target = result.target.clone();
        let scope_pages = result.scope_pages.clone();
        let total_objects = result.total_objects;
        let envelope = apply_bounded_collection(
            &result.objects,
            &limits,
            &scope,
            &source,
            document.warnings,
            |objects| {
                serde_json::to_value(PeekResult {
                    target: target.clone(),
                    scope_pages: scope_pages.clone(),
                    total_objects,
                    objects,
                })
                .map_err(output_serialization_error)
            },
        )?;
        return write_envelope_mode(&envelope, args.limits.warning_mode);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "Peek: {:?}", result.target).map_err(stdout_error)?;
    writeln!(writer, "Objects: {}", result.total_objects).map_err(stdout_error)?;
    for item in &result.objects {
        let roles = item
            .relationships
            .iter()
            .map(|relationship| format!("{:?}", relationship.role))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            writer,
            "[{}] {:?} page {:?}: {}",
            item.object.id, item.object.kind, item.object.page, roles
        )
        .map_err(stdout_error)?;
    }
    emit_warnings(&document.warnings, args.quiet, args.json_errors)
}

struct ResolveArgs<'a> {
    path: &'a Path,
    loader: &'a DocumentLoader<'a>,
    text: &'a str,
    kind: Option<SemanticKind>,
    pages: Option<PageRange>,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
}

fn resolve(args: ResolveArgs<'_>) -> Result<(), DocsightError> {
    let source = args.loader.open_source(args.path)?;
    let document = args.loader.load(&source)?;
    let result = resolve_descriptor(&document, args.text, args.kind, args.pages)?;
    let query_scope = serde_json::to_string(&result.query).map_err(output_serialization_error)?;
    let scope = continuation_scope("resolve", &query_scope);
    let limits = bounded_machine_limits(args.limits, DEFAULT_RESOLVE_ITEMS);

    if args.ndjson {
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            limits.clone(),
            scope,
            source.sha256().to_owned(),
            1 + result.candidates.len(),
        )?;
        writer.write_meta(&(&source).into())?;
        let summary = serde_json::to_value(ResolveNdjsonSummary {
            query: result.query.clone(),
            status: result.status,
            total_candidates: result.total_candidates,
        })
        .map_err(output_serialization_error)?;
        if !writer.write_item("resolve.summary", &summary)? {
            writer.write_warnings(&document.warnings)?;
            writer.finish()?;
            return Ok(());
        }
        for candidate in &result.candidates {
            let value = serde_json::to_value(candidate).map_err(output_serialization_error)?;
            if !writer.write_item("resolve.candidate", &value)? {
                break;
            }
        }
        writer.write_warnings(&document.warnings)?;
        writer.finish()?;
        return Ok(());
    }

    if args.json {
        let query = result.query.clone();
        let status = result.status;
        let total_candidates = result.total_candidates;
        let envelope = apply_bounded_collection(
            &result.candidates,
            &limits,
            &scope,
            &source,
            document.warnings,
            |candidates| {
                serde_json::to_value(ResolveResult {
                    query: query.clone(),
                    status,
                    total_candidates,
                    candidates,
                })
                .map_err(output_serialization_error)
            },
        )?;
        return write_envelope_mode(&envelope, args.limits.warning_mode);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "Resolve: {:?}", result.status).map_err(stdout_error)?;
    for candidate in &result.candidates {
        writeln!(
            writer,
            "[{:.6}] [{}] {:?} page {:?}",
            candidate.score, candidate.object.id, candidate.object.kind, candidate.object.page
        )
        .map_err(stdout_error)?;
    }
    emit_warnings(&document.warnings, args.quiet, args.json_errors)
}

struct ContextArgs<'a> {
    path: &'a Path,
    loader: &'a DocumentLoader<'a>,
    object: Option<&'a str>,
    find: Option<&'a str>,
    kind: Option<SemanticKind>,
    include: &'a [ContextInclude],
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_context(
    document: &Document,
    source: &DocumentSource,
    object: Option<&str>,
    find: Option<&str>,
    kind: Option<SemanticKind>,
    include: &[ContextInclude],
    password: &[u8],
    budget: &docsight_core::ResourceBudget,
) -> Result<(ContextResult, Vec<Diagnostic>), DocsightError> {
    let include_set = include.iter().copied().collect::<BTreeSet<_>>();
    if include_set.len() != include.len() {
        return Err(DocsightError::InvalidArgument {
            message: "context --include values must not be duplicated".to_owned(),
        });
    }
    let mut warnings = document.warnings.clone();
    let (status, selection, total_candidates, candidates, target) = match (object, find) {
        (Some(object_id), None) if kind.is_none() => {
            context_neighborhood(document, object_id, false)?;
            let id = ObjectId::from_raw(object_id)?;
            let reason = ResolveReason {
                code: docsight_search::ResolveReasonCode::ExplicitObjectId,
                score: 1.0,
                weight: 1.0,
                contribution: 1.0,
                evidence: Some(object_id.to_owned()),
            };
            (
                ResolveStatus::Resolved,
                ContextSelection {
                    mode: ContextSelectionMode::ExplicitObject,
                    descriptor: None,
                    chosen_object: Some(id),
                    matched_range: None,
                    reasons: vec![reason],
                },
                0,
                Vec::new(),
                Some(id),
            )
        }
        (Some(_), None) => {
            return Err(DocsightError::InvalidArgument {
                message: "context --kind is valid only with --find".to_owned(),
            });
        }
        (None, Some(query)) => {
            let resolved = resolve_descriptor(document, query, kind, None)?;
            let chosen = (resolved.status == ResolveStatus::Resolved)
                .then(|| resolved.candidates.first())
                .flatten();
            let selection = ContextSelection {
                mode: ContextSelectionMode::Find,
                descriptor: Some(query.to_owned()),
                chosen_object: chosen.map(|candidate| candidate.object.id),
                matched_range: chosen.and_then(|candidate| candidate.matched_range.clone()),
                reasons: chosen
                    .map(|candidate| candidate.reasons.clone())
                    .unwrap_or_default(),
            };
            let target = chosen.map(|candidate| candidate.object.id);
            let total_candidates = resolved.total_candidates;
            let candidates = if resolved.status == ResolveStatus::Resolved {
                Vec::new()
            } else {
                resolved.candidates
            };
            (
                resolved.status,
                selection,
                total_candidates,
                candidates,
                target,
            )
        }
        (Some(_), Some(_)) => {
            return Err(DocsightError::InvalidArgument {
                message: "context accepts either an object target or --find, not both".to_owned(),
            });
        }
        (None, None) => {
            return Err(DocsightError::InvalidArgument {
                message: "context requires an object target or --find".to_owned(),
            });
        }
    };
    let package = target
        .as_ref()
        .map(|target_id| {
            build_context_package(
                document,
                source,
                target_id,
                &include_set,
                password,
                budget,
                &mut warnings,
            )
        })
        .transpose()?;
    let result = ContextResult {
        status,
        selection,
        context: package,
        total_candidates,
        candidates,
    };
    Ok((result, warnings))
}

fn context(args: ContextArgs<'_>) -> Result<(), DocsightError> {
    let source = args.loader.open_source(args.path)?;
    let document = args.loader.load(&source)?;
    let (result, warnings) = evaluate_context(
        &document,
        &source,
        args.object,
        args.find,
        args.kind,
        args.include,
        args.loader.password(),
        args.loader.budget(),
    )?;
    let scope_input = serde_json::to_string(&serde_json::json!({
        "object": args.object,
        "find": args.find,
        "kind": args.kind,
        "include": args.include
    }))
    .map_err(output_serialization_error)?;
    let scope = continuation_scope("context", &scope_input);
    let limits = bounded_machine_limits(args.limits, DEFAULT_RESOLVE_ITEMS);

    if args.ndjson {
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            limits.clone(),
            scope,
            source.sha256().to_owned(),
            1 + result.candidates.len(),
        )?;
        writer.write_meta(&(&source).into())?;
        let summary = serde_json::to_value(ContextResult {
            status: result.status,
            selection: result.selection.clone(),
            context: result.context.clone(),
            total_candidates: result.total_candidates,
            candidates: Vec::new(),
        })
        .map_err(output_serialization_error)?;
        if !writer.write_item("context", &summary)? {
            writer.write_warnings(&warnings)?;
            writer.finish()?;
            return Ok(());
        }
        for candidate in &result.candidates {
            let value = serde_json::to_value(candidate).map_err(output_serialization_error)?;
            if !writer.write_item("context.candidate", &value)? {
                break;
            }
        }
        writer.write_warnings(&warnings)?;
        writer.finish()?;
        return Ok(());
    }

    if args.json {
        let status = result.status;
        let selection = result.selection.clone();
        let package = result.context.clone();
        let total_candidates = result.total_candidates;
        let envelope = apply_bounded_collection(
            &result.candidates,
            &limits,
            &scope,
            &source,
            warnings,
            |candidates| {
                serde_json::to_value(ContextResult {
                    status,
                    selection: selection.clone(),
                    context: package.clone(),
                    total_candidates,
                    candidates,
                })
                .map_err(output_serialization_error)
            },
        )?;
        return write_envelope_mode(&envelope, args.limits.warning_mode);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "Context: {:?}", result.status).map_err(stdout_error)?;
    if let Some(chosen) = &result.selection.chosen_object {
        writeln!(writer, "Object: {chosen}").map_err(stdout_error)?;
    }
    if let Some(package) = &result.context {
        writeln!(writer, "Page: {:?}", package.target.page).map_err(stdout_error)?;
        writeln!(writer, "Kind: {:?}", package.target.kind).map_err(stdout_error)?;
    }
    emit_warnings(&warnings, args.quiet, args.json_errors)
}

fn build_context_package(
    document: &Document,
    source: &DocumentSource,
    target_id: &ObjectId,
    include: &BTreeSet<ContextInclude>,
    password: &[u8],
    budget: &docsight_core::ResourceBudget,
    warnings: &mut Vec<Diagnostic>,
) -> Result<ContextPackage, DocsightError> {
    let neighborhood = context_neighborhood(
        document,
        target_id.as_str(),
        include.contains(&ContextInclude::Related),
    )?;
    let target = neighborhood
        .objects
        .iter()
        .find(|entry| {
            entry.object.id == *target_id
                && entry
                    .relationships
                    .iter()
                    .any(|relationship| relationship.role == ViewportRole::Target)
        })
        .map(|entry| entry.object.clone())
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: target_id.to_string(),
        })?;
    let resolved = document
        .resolve_object(target_id.as_str())?
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: target_id.to_string(),
        })?;
    let page = target
        .page
        .and_then(|number| document.page(number))
        .map(|page| ContextPage {
            number: page.number,
            width_pt: page.width_pt,
            height_pt: page.height_pt,
        });
    let target_section = if document.format == DocumentFormat::Docx {
        match resolved.anchor_block() {
            Some(block) => document.section_for_block(&block.id)?,
            None => target
                .page
                .and_then(|number| document.page(number))
                .and_then(|page| page.section_index)
                .and_then(|index| {
                    document
                        .sections
                        .iter()
                        .find(|section| section.section_index == index)
                }),
        }
    } else {
        None
    };
    let (section, section_status, section_reason) = match document.format {
        DocumentFormat::Pdf => (
            None,
            ContextSectionStatus::NotApplicable,
            Some("PDF documents do not have DOCX sections".to_owned()),
        ),
        DocumentFormat::Docx if let Some(section) = target_section => (
            Some(ContextSection {
                id: section.id,
                index: section.section_index,
            }),
            ContextSectionStatus::Exact,
            None,
        ),
        DocumentFormat::Docx => {
            warnings.push(Diagnostic {
                code: "CONTEXT_SECTION_UNAVAILABLE".to_owned(),
                severity: DiagnosticSeverity::Warning,
                message: "the target page cannot be assigned to one canonical DOCX section"
                    .to_owned(),
                effect: "context omits the containing section".to_owned(),
                object: Some(*target_id),
                page: target.page,
                occurrences: None,
            });
            (
                None,
                ContextSectionStatus::Unavailable,
                Some("canonical page-to-section mapping is unavailable".to_owned()),
            )
        }
    };
    let content = if include.contains(&ContextInclude::Content) {
        Some(context_content(&resolved)?)
    } else {
        None
    };
    let provenance = include.contains(&ContextInclude::Provenance).then(|| {
        let span = resolved.source();
        ContextProvenance {
            source_path: span.path.clone(),
            source_offset: span.offset,
            source_length: span.length,
            confidence: resolved.confidence(),
        }
    });
    let fidelity = if include.contains(&ContextInclude::Fidelity) {
        match resolved.anchor_block() {
            Some(_) => {
                let prepared =
                    PreparedDocument::open_with_password_and_budget(source, password, budget)?;
                let glyph_coverage = docsight_render::glyph_coverage_prepared(&prepared)?;
                let evidence = compute_evidence(document, source, target_id, None, glyph_coverage)?;
                Some(ContextFidelity {
                    available: true,
                    text: Some(evidence.fidelity.text),
                    structure: Some(evidence.fidelity.structure),
                    geometry: Some(evidence.fidelity.geometry),
                    visual: Some(evidence.fidelity.visual),
                    reasons: evidence.fidelity.reasons,
                })
            }
            None => {
                warnings.push(Diagnostic {
                    code: "CONTEXT_FIDELITY_UNAVAILABLE".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: "object-level fidelity is unavailable for an object outside the reading flow".to_owned(),
                    effect: "context exposes provenance and geometry but no fidelity scores"
                        .to_owned(),
                    object: Some(*target_id),
                    page: target.page,
                    occurrences: None,
                });
                Some(ContextFidelity {
                    available: false,
                    text: None,
                    structure: None,
                    geometry: None,
                    visual: None,
                    reasons: vec!["CONTEXT_FIDELITY_UNAVAILABLE".to_owned()],
                })
            }
        }
    } else {
        None
    };
    let geometry = include
        .contains(&ContextInclude::Geometry)
        .then(|| ContextGeometry {
            available: target.page.is_some() && target.bbox.is_some(),
            coordinate_system: "page-local points at 1/72 inch with top-left origin",
            page: target.page,
            bbox: target.bbox,
            z_index: target.z_index,
            reading_order: target.reading_order,
        });
    let heading = include
        .contains(&ContextInclude::Heading)
        .then(|| first_related(&neighborhood.objects, &[ViewportRole::ParentHeading]))
        .flatten();
    let neighbors = include.contains(&ContextInclude::Neighbors).then(|| {
        related_objects(
            &neighborhood.objects,
            &[ViewportRole::Previous, ViewportRole::Next],
        )
    });
    let related = include.contains(&ContextInclude::Related).then(|| {
        related_objects(
            &neighborhood.objects,
            &[ViewportRole::RelatedCaption, ViewportRole::RelatedNote],
        )
    });
    let container = resolved
        .container()
        .map(|container| ContextContainerObject {
            id: container.id,
            kind: container.kind,
        });
    Ok(ContextPackage {
        target,
        containers: ContextContainers {
            page,
            section,
            section_status,
            section_reason,
            object: container,
        },
        heading,
        neighbors,
        related,
        content,
        geometry,
        fidelity,
        provenance,
    })
}

fn first_related(
    objects: &[ViewportObject],
    roles: &[ViewportRole],
) -> Option<ContextRelatedObject> {
    related_objects(objects, roles).into_iter().next()
}

fn related_objects(
    objects: &[ViewportObject],
    roles: &[ViewportRole],
) -> Vec<ContextRelatedObject> {
    let mut related = objects
        .iter()
        .flat_map(|entry| {
            entry
                .relationships
                .iter()
                .filter(|relationship| roles.contains(&relationship.role))
                .map(|relationship| ContextRelatedObject {
                    role: relationship.role,
                    confidence: relationship.confidence,
                    provenance: relationship.provenance.clone(),
                    object: entry.object.clone(),
                })
        })
        .collect::<Vec<_>>();
    related.sort_by(|left, right| {
        left.object
            .page
            .unwrap_or(u32::MAX)
            .cmp(&right.object.page.unwrap_or(u32::MAX))
            .then_with(|| left.object.reading_order.cmp(&right.object.reading_order))
            .then_with(|| left.object.id.cmp(&right.object.id))
            .then_with(|| format!("{:?}", left.role).cmp(&format!("{:?}", right.role)))
    });
    related
}

struct DiffCommandArgs<'a> {
    before: &'a Path,
    after: &'a Path,
    password_before: &'a [u8],
    password_after: &'a [u8],
    summary: bool,
    json: bool,
    ndjson: bool,
    out_dir: Option<&'a Path>,
    options: DiffOptions,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
    max_document_bytes: u64,
    budget: &'a docsight_core::ResourceBudget,
}

#[derive(Serialize)]
struct DiffNdjsonSummary<'a> {
    #[serde(flatten)]
    summary: &'a DiffSummary,
    before_document: &'a DiffDocumentIdentity,
    after_document: &'a DiffDocumentIdentity,
}

#[derive(Serialize)]
struct DiffNdjsonVisualSummary<'a> {
    authoritative: bool,
    evidence_status: docsight_diff::VisualDiffEvidenceStatus,
    reason_codes: &'a [String],
    dpi: u16,
    threshold: u8,
    pages_before: u32,
    pages_after: u32,
    layout_changed_pages: u32,
    layout_regression_score: f32,
    largest_drift_pt: Option<f32>,
    largest_drift_page: Option<u32>,
    page_diff_count: usize,
}

impl<'a> From<&'a VisualDiff> for DiffNdjsonVisualSummary<'a> {
    fn from(visual: &'a VisualDiff) -> Self {
        Self {
            authoritative: visual.authoritative,
            evidence_status: visual.evidence_status,
            reason_codes: &visual.reason_codes,
            dpi: visual.dpi,
            threshold: visual.threshold,
            pages_before: visual.pages_before,
            pages_after: visual.pages_after,
            layout_changed_pages: visual.layout_changed_pages,
            layout_regression_score: visual.layout_regression_score,
            largest_drift_pt: visual.largest_drift_pt,
            largest_drift_page: visual.largest_drift_page,
            page_diff_count: visual.page_diffs.len(),
        }
    }
}

fn diff(args: DiffCommandArgs<'_>) -> Result<(), DocsightError> {
    let source_before = DocumentSource::open_with_limit(args.before, args.max_document_bytes)?;
    let source_after = DocumentSource::open_with_limit(args.after, args.max_document_bytes)?;
    let mut diff_result = diff_documents_with_passwords_and_budget(
        &source_before,
        &source_after,
        &args.options,
        args.password_before,
        args.password_after,
        args.budget,
    )?;
    let visual_files = args
        .out_dir
        .map(|_| take_visual_diff_files(&mut diff_result));

    if args.ndjson {
        let visual_items = match &diff_result.visual {
            Some(visual) => visual.page_diffs.len().checked_add(1).ok_or_else(|| {
                DocsightError::ResourceLimit {
                    resource: "visual diff NDJSON event count".to_owned(),
                    limit: u64::MAX,
                }
            })?,
            None => 0,
        };
        let expected_items = 1_usize
            .checked_add(visual_items)
            .and_then(|count| count.checked_add(diff_result.semantic.lineage.len()))
            .and_then(|count| count.checked_add(diff_result.semantic.records.len()))
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "diff NDJSON event count".to_owned(),
                limit: u64::MAX,
            })?;
        let scope = continuation_scope(
            "diff",
            &format!(
                "before={};after={};visual={};dpi={};threshold={};artifacts={}",
                source_before.sha256(),
                source_after.sha256(),
                args.options.visual || args.out_dir.is_some(),
                args.options.dpi,
                args.options.threshold,
                args.out_dir.is_some()
            ),
        );
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            args.limits.clone(),
            scope,
            source_after.sha256().to_owned(),
            expected_items,
        )?;
        writer.write_meta(&(&source_after).into())?;
        let summary_val = serde_json::to_value(DiffNdjsonSummary {
            summary: &diff_result.summary,
            before_document: &diff_result.before_document,
            after_document: &diff_result.after_document,
        })
        .map_err(output_serialization_error)?;
        writer.write_item("diff.summary", &summary_val)?;
        if let Some(visual) = &diff_result.visual {
            let visual_summary = serde_json::to_value(DiffNdjsonVisualSummary::from(visual))
                .map_err(output_serialization_error)?;
            writer.write_item("diff.visual", &visual_summary)?;
            for page in &visual.page_diffs {
                let page_value = serde_json::to_value(page).map_err(output_serialization_error)?;
                if !writer.write_item("diff.visual.page", &page_value)? {
                    break;
                }
            }
        }
        for record in &diff_result.semantic.lineage {
            let record_val = serde_json::to_value(record).map_err(output_serialization_error)?;
            if !writer.write_item("diff.lineage", &record_val)? {
                break;
            }
        }
        for record in &diff_result.semantic.records {
            let record_val = serde_json::to_value(record).map_err(output_serialization_error)?;
            if !writer.write_item("diff.semantic", &record_val)? {
                break;
            }
        }
        writer.write_warnings(&diff_result.warnings)?;
        writer.finish()?;
        publish_visual_diff(args.out_dir, visual_files.as_ref())?;
        return Ok(());
    }

    if args.json {
        let output = build_single_json(
            &source_after,
            &diff_result,
            diff_result.warnings.clone(),
            args.limits,
        )?;
        publish_visual_diff(args.out_dir, visual_files.as_ref())?;
        return write_stdout_bytes(&output);
    }

    publish_visual_diff(args.out_dir, visual_files.as_ref())?;
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "{}", diff_result.summary.format_summary()).map_err(stdout_error)?;
    if !args.summary {
        for record in diff_result
            .semantic
            .lineage
            .iter()
            .filter(|record| record.status == docsight_diff::LineageStatus::Ambiguous)
        {
            writeln!(
                writer,
                "  ! ambiguous {} lineage {} with {} candidates",
                record.target_type,
                record.id,
                record.candidates.len()
            )
            .map_err(stdout_error)?;
        }
        for record in &diff_result.semantic.records {
            let page_str = record.page.map(|p| format!(" [p.{p}]")).unwrap_or_default();
            writeln!(
                writer,
                "  * {:<8} {}{}: {}",
                record.kind, record.target_type, page_str, record.description
            )
            .map_err(stdout_error)?;
        }
    }
    if let Some(dir) = args.out_dir {
        writeln!(writer, "Visual diffs written to {}", dir.display()).map_err(stdout_error)?;
    }
    emit_warnings(&diff_result.warnings, args.quiet, args.json_errors)
}

fn take_visual_diff_files(
    result: &mut docsight_diff::DocumentDiffResult,
) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    if let Some(visual) = result.visual.as_mut() {
        for page in &mut visual.page_diffs {
            if let Some(bytes) = page.diff_png.take()
                && let Some(artifact) = page.artifact.as_ref()
            {
                files.insert(artifact.relative_path.clone(), bytes);
            }
        }
    }
    files
}

fn publish_visual_diff(
    out_dir: Option<&Path>,
    files: Option<&BTreeMap<String, Vec<u8>>>,
) -> Result<(), DocsightError> {
    match (out_dir, files) {
        (Some(out_dir), Some(files)) => write_directory_atomic(out_dir, files),
        (Some(out_dir), None) => write_directory_atomic(out_dir, &BTreeMap::new()),
        (None, _) => Ok(()),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct FingerprintRecord {
    file_sha256: String,
    engine: String,
    ooxml_engine: String,
    pdf_engine: String,
    raster_engine: String,
    fonts: String,
    layout_profile: String,
    result_fingerprint: String,
}

fn fingerprint(
    path: &Path,
    json: bool,
    ndjson: bool,
    limits: &QueryLimits,
    quiet: bool,
    json_errors: bool,
    max_document_bytes: u64,
) -> Result<(), DocsightError> {
    let source = DocumentSource::open_with_limit(path, max_document_bytes)?;
    let fingerprint = reproduction_fingerprint(&source)?;
    let record = FingerprintRecord {
        file_sha256: source.sha256().to_owned(),
        engine: fingerprint.engine,
        ooxml_engine: fingerprint.ooxml_engine,
        pdf_engine: fingerprint.pdf_engine,
        raster_engine: fingerprint.raster_engine,
        fonts: fingerprint.fonts,
        layout_profile: fingerprint.layout_profile,
        result_fingerprint: fingerprint.result_fingerprint,
    };

    if ndjson {
        return write_single_ndjson(&source, "fingerprint", "fingerprint", &record, &[], limits);
    }

    if json {
        return write_single_json(&source, &record, Vec::new(), limits);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "{:<18} {}", "file_sha256", record.file_sha256).map_err(stdout_error)?;
    writeln!(writer, "{:<18} {}", "engine", record.engine).map_err(stdout_error)?;
    writeln!(writer, "{:<18} {}", "ooxml_engine", record.ooxml_engine).map_err(stdout_error)?;
    writeln!(writer, "{:<18} {}", "pdf_engine", record.pdf_engine).map_err(stdout_error)?;
    writeln!(writer, "{:<18} {}", "raster_engine", record.raster_engine).map_err(stdout_error)?;
    writeln!(writer, "{:<18} {}", "fonts", record.fonts).map_err(stdout_error)?;
    writeln!(writer, "{:<18} {}", "layout_profile", record.layout_profile).map_err(stdout_error)?;
    writeln!(
        writer,
        "{:<18} {}",
        "result_fingerprint", record.result_fingerprint
    )
    .map_err(stdout_error)?;
    emit_warnings(&[], quiet, json_errors)
}

struct ObjectEvidence {
    source: DocumentSource,
    record: EvidenceRecord,
    warnings: Vec<Diagnostic>,
}

fn object_evidence(
    path: &Path,
    loader: &DocumentLoader<'_>,
    object: &str,
    render_dpi: u16,
) -> Result<ObjectEvidence, DocsightError> {
    let source = loader.open_source(path)?;
    let document = loader.load(&source)?;
    let object_id = ObjectId::from_raw(object).map_err(|_| DocsightError::ObjectNotFound {
        object: object.to_owned(),
    })?;
    let mut warnings = document.warnings.clone();
    let request = RenderRequest {
        target: RenderTarget::Object {
            id: object.to_owned(),
        },
        dpi: render_dpi,
    };
    let prepared = PreparedDocument::open_with_password_and_budget(
        &source,
        loader.password(),
        loader.budget(),
    )?;
    let render_fingerprint =
        match render_prepared(&prepared, &request, RenderOutputMode::PngAndPixels) {
            Ok(rendered) => {
                warnings.extend(rendered.warnings.iter().cloned());
                Some(digest_bytes(rendered.png()))
            }
            Err(error) => {
                let error_code = error.diagnostic().code;
                warnings.push(Diagnostic {
                    code: "RENDER_FINGERPRINT_UNAVAILABLE".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "render fingerprint was not computed for {object} ({error_code}): {error}"
                    ),
                    effect: "visual provenance for this object is missing".to_owned(),
                    object: Some(object_id),
                    page: None,
                    occurrences: None,
                });
                None
            }
        };
    let glyph_coverage = docsight_render::glyph_coverage_prepared(&prepared)?;
    let record = compute_evidence(
        &document,
        &source,
        &object_id,
        render_fingerprint,
        glyph_coverage,
    )?;
    Ok(ObjectEvidence {
        source,
        record,
        warnings: docsight_agent::consolidate_warnings(warnings),
    })
}

struct EvidenceArgs<'a> {
    path: &'a Path,
    loader: &'a DocumentLoader<'a>,
    object: &'a str,
    render_dpi: u16,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
}

fn evidence(args: EvidenceArgs<'_>) -> Result<(), DocsightError> {
    let ObjectEvidence {
        source,
        record,
        warnings,
    } = object_evidence(args.path, args.loader, args.object, args.render_dpi)?;

    if args.ndjson {
        return write_single_ndjson(
            &source,
            "evidence",
            "evidence",
            &record,
            &warnings,
            args.limits,
        );
    }

    if args.json {
        return write_single_json(&source, &record, warnings, args.limits);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "Evidence for {}:", record.object_id).map_err(stdout_error)?;
    writeln!(writer, "  Kind:              {:?}", record.kind).map_err(stdout_error)?;
    writeln!(writer, "  Source Path:       {}", record.source_path).map_err(stdout_error)?;
    if let Some(page) = record.page {
        writeln!(writer, "  Page:              {}", page).map_err(stdout_error)?;
    }
    if let Some(bbox) = record.bbox {
        writeln!(
            writer,
            "  Bounding Box:      [{:.1}, {:.1}, {:.1}, {:.1}]",
            bbox.x0, bbox.y0, bbox.x1, bbox.y1
        )
        .map_err(stdout_error)?;
    }
    if let Some(conf) = record.confidence {
        writeln!(writer, "  Confidence:        {:.3}", conf).map_err(stdout_error)?;
    }
    writeln!(writer, "  Fidelity Profile:").map_err(stdout_error)?;
    writeln!(writer, "    Text:            {:.3}", record.fidelity.text).map_err(stdout_error)?;
    writeln!(
        writer,
        "    Structure:       {:.3}",
        record.fidelity.structure
    )
    .map_err(stdout_error)?;
    writeln!(
        writer,
        "    Geometry:        {:.3}",
        record.fidelity.geometry
    )
    .map_err(stdout_error)?;
    writeln!(writer, "    Visual:          {:.3}", record.fidelity.visual).map_err(stdout_error)?;
    if !record.fidelity.reasons.is_empty() {
        writeln!(
            writer,
            "    Reasons:         {}",
            record.fidelity.reasons.join(", ")
        )
        .map_err(stdout_error)?;
    }
    if let Some(ref fp) = record.render_fingerprint {
        writeln!(writer, "  Render Hash:       {}", fp).map_err(stdout_error)?;
    }
    if !record.text_fragment.is_empty() {
        writeln!(writer, "  Source Fragment:   {:?}", record.text_fragment)
            .map_err(stdout_error)?;
    }
    emit_warnings(&warnings, args.quiet, args.json_errors)
}

struct CoverageArgs<'a> {
    path: &'a Path,
    loader: &'a DocumentLoader<'a>,
    page: Option<u32>,
    regions: bool,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
}

fn coverage(args: CoverageArgs<'_>) -> Result<(), DocsightError> {
    let source = args.loader.open_source(args.path)?;
    let doc = args.loader.load(&source)?;
    let prepared = PreparedDocument::open_with_password_and_budget(
        &source,
        args.loader.password(),
        args.loader.budget(),
    )?;
    let glyph_coverage = docsight_render::glyph_coverage_prepared(&prepared)?;
    let report = compute_coverage(&doc, &source, args.page, args.regions, glyph_coverage)?;
    let scope = coverage_continuation_scope(args.page, args.regions);

    if args.ndjson {
        let stdout = io::stdout();
        let mut writer = NdjsonWriter::new(
            stdout.lock(),
            args.limits.clone(),
            scope.clone(),
            source.sha256().to_owned(),
            1 + report.pages.len(),
        )?;
        writer.write_meta(&(&source).into())?;
        let global_val =
            serde_json::to_value(&report.global).map_err(output_serialization_error)?;
        writer.write_item("coverage.global", &global_val)?;
        for page_cov in &report.pages {
            let page_val = serde_json::to_value(page_cov).map_err(output_serialization_error)?;
            if !writer.write_item("coverage.page", &page_val)? {
                break;
            }
        }
        writer.write_warnings(&doc.warnings)?;
        writer.finish()?;
        return Ok(());
    }

    if args.json {
        return write_single_json(&source, &report, doc.warnings, args.limits);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "Coverage Report:").map_err(stdout_error)?;
    writeln!(writer, "  Format:              {}", report.format).map_err(stdout_error)?;
    writeln!(
        writer,
        "  Overall Fidelity:    {:.3}",
        report.global.overall_fidelity
    )
    .map_err(stdout_error)?;
    writeln!(
        writer,
        "  Text Fidelity:       {:.3} ({})",
        report.global.text.score,
        report.global.text.status.as_str()
    )
    .map_err(stdout_error)?;
    writeln!(
        writer,
        "  Structure Fidelity:  {:.3} ({})",
        report.global.structure.score,
        report.global.structure.status.as_str()
    )
    .map_err(stdout_error)?;
    writeln!(
        writer,
        "  Geometry Fidelity:   {:.3} ({})",
        report.global.geometry.score,
        report.global.geometry.status.as_str()
    )
    .map_err(stdout_error)?;
    writeln!(
        writer,
        "  Visual Fidelity:     {:.3} ({})",
        report.global.visual.score,
        report.global.visual.status.as_str()
    )
    .map_err(stdout_error)?;
    writeln!(
        writer,
        "  Affected Objects:    {}",
        report.affected_objects_count
    )
    .map_err(stdout_error)?;
    if !report.reason_codes.is_empty() {
        writeln!(
            writer,
            "  Reason Codes:        {}",
            report.reason_codes.join(", ")
        )
        .map_err(stdout_error)?;
    }
    if args.regions {
        writeln!(writer, "\nAddressable Regions:").map_err(stdout_error)?;
        for page_cov in &report.pages {
            for reg in &page_cov.regions {
                let obj_str = reg
                    .object_id
                    .as_ref()
                    .map(|o| o.as_str())
                    .unwrap_or("<page>");
                writeln!(
                    writer,
                    "  * Page {:>2} [{}] {}: {}",
                    reg.page, obj_str, reg.reason_code, reg.description
                )
                .map_err(stdout_error)?;
            }
        }
    }
    emit_warnings(&doc.warnings, args.quiet, args.json_errors)
}

struct HitArgs<'a> {
    path: &'a Path,
    loader: &'a DocumentLoader<'a>,
    page: u32,
    point: Option<&'a str>,
    bbox: Option<&'a str>,
    json: bool,
    ndjson: bool,
    limits: &'a QueryLimits,
    quiet: bool,
    json_errors: bool,
}

pub(crate) fn parse_point(input: &str) -> Result<(f32, f32), DocsightError> {
    let parts: Vec<&str> = input.split(',').map(|s| s.trim()).collect();
    if parts.len() != 2 {
        return Err(DocsightError::InvalidArgument {
            message: "point must be formatted as x,y".to_owned(),
        });
    }
    let x: f32 = parts[0]
        .parse()
        .map_err(|_| DocsightError::InvalidArgument {
            message: format!("invalid x coordinate: {}", parts[0]),
        })?;
    let y: f32 = parts[1]
        .parse()
        .map_err(|_| DocsightError::InvalidArgument {
            message: format!("invalid y coordinate: {}", parts[1]),
        })?;
    Ok((x, y))
}

fn hit(args: HitArgs<'_>) -> Result<(), DocsightError> {
    let query = match (args.point, args.bbox) {
        (Some(pt), None) => {
            let (x, y) = parse_point(pt)?;
            HitQuery::Point(x, y)
        }
        (None, Some(bb)) => {
            let rect =
                parse_bbox(bb).map_err(|msg| DocsightError::InvalidArgument { message: msg })?;
            HitQuery::BBox(rect)
        }
        (Some(_), Some(_)) => {
            return Err(DocsightError::InvalidArgument {
                message: "cannot provide both --point and --bbox".to_owned(),
            });
        }
        (None, None) => {
            return Err(DocsightError::InvalidArgument {
                message: "either --point <x,y> or --bbox <x0,y0,x1,y1> must be provided".to_owned(),
            });
        }
    };

    let source = args.loader.open_source(args.path)?;
    let (doc, spatial_index) = args.loader.load_with_spatial_index(&source)?;
    let result = match spatial_index.as_ref() {
        Some(index) => docsight_render::hit_test_with_index(&doc, args.page, &query, index)?,
        None => docsight_render::hit_test(&doc, args.page, &query)?,
    };

    if args.ndjson {
        return write_single_ndjson(&source, "hit", "hit", &result, &doc.warnings, args.limits);
    }

    if args.json {
        return write_single_json(&source, &result, doc.warnings, args.limits);
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    match query {
        HitQuery::Point(x, y) => {
            writeln!(
                writer,
                "Hit Test on Page {} at point ({:.1}, {:.1}):",
                args.page, x, y
            )
            .map_err(stdout_error)?;
        }
        HitQuery::BBox(rect) => {
            writeln!(
                writer,
                "Hit Test on Page {} in bbox [{:.1}, {:.1}, {:.1}, {:.1}]:",
                args.page, rect.x0, rect.y0, rect.x1, rect.y1
            )
            .map_err(stdout_error)?;
        }
    }
    writeln!(writer, "  Hits: {}", result.total_hits).map_err(stdout_error)?;
    for (idx, target) in result.targets.iter().enumerate() {
        writeln!(
            writer,
            "  {}. [{}] {:?} (z: {}, order: {})",
            idx + 1,
            target.object_id,
            target.kind,
            target.z_index,
            target.reading_order
        )
        .map_err(stdout_error)?;
        writeln!(writer, "     Source:   {}", target.source_path).map_err(stdout_error)?;
        writeln!(
            writer,
            "     BBox:     [{:.1}, {:.1}, {:.1}, {:.1}]",
            target.bbox.x0, target.bbox.y0, target.bbox.x1, target.bbox.y1
        )
        .map_err(stdout_error)?;
        if let Some(ref cell) = target.cell {
            writeln!(
                writer,
                "     Cell:     row {}, col {} (span {}x{})",
                cell.row, cell.column, cell.row_span, cell.column_span
            )
            .map_err(stdout_error)?;
        }
        if !target.text_snippet.is_empty() {
            writeln!(writer, "     Snippet:  {:?}", target.text_snippet).map_err(stdout_error)?;
        }
    }

    emit_warnings(&doc.warnings, args.quiet, args.json_errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_hasher_is_canonical_and_field_delimited() -> Result<(), DocsightError> {
        let base = FindRequest {
            pattern: "alpha".to_owned(),
            mode: FindMode::Literal,
            ignore_case: false,
            kinds: BTreeSet::from([FindObjectKind::Paragraph, FindObjectKind::Heading]),
            pages: Some((1, 2)),
            region: Some(Rect::new(0.0, 1.0, 10.0, 20.0)?),
        };
        let neg_zero = FindRequest {
            region: Some(Rect::new(-0.0, 1.0, 10.0, 20.0)?),
            ..base.clone()
        };
        assert_eq!(
            find_continuation_scope(&base),
            find_continuation_scope(&neg_zero)
        );
        assert_eq!(
            find_continuation_scope(&base),
            find_continuation_scope(&base)
        );

        let reordered_mode = FindRequest {
            mode: FindMode::Regex,
            ..base.clone()
        };
        assert_ne!(
            find_continuation_scope(&base),
            find_continuation_scope(&reordered_mode)
        );

        let mut left = ScopeHasher::new("find");
        left.str("a|b");
        left.str("c");
        let mut right = ScopeHasher::new("find");
        right.str("a");
        right.str("b|c");
        assert_ne!(left.finish("find"), right.finish("find"));

        assert_eq!(
            coverage_continuation_scope(Some(1), true),
            coverage_continuation_scope(Some(1), true)
        );
        assert_ne!(
            coverage_continuation_scope(Some(1), true),
            coverage_continuation_scope(Some(1), false)
        );
        assert_ne!(
            coverage_continuation_scope(Some(1), false),
            coverage_continuation_scope(None, false)
        );
        Ok(())
    }
}
