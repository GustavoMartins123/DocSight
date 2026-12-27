use docsight_core::{
    Block, BlockContent, BlockKind, Document, DocumentFormat, DocumentMetadata, DocumentSource,
    HeadingBlock, IrVersion, LayoutFlags, ObjectId, Page, ParagraphBlock, Rect, Section,
    SourceSpan, TableBlock, TableCell, TrackedChanges, compute_coverage, validate_canonical,
};
use docsight_diff::{diff_semantic, diff_visual};
use docsight_layout::layout_docx;
use docsight_ooxml::parse_docx;
use docsight_pdf::PdfDocument;
use docsight_render::{
    RenderRequest, RenderTarget,
    trace::{create_proof_bundle, record_trace, verify_proof_bundle, verify_trace},
};
use docsight_search::{FindMode, FindRequest, execute_spatial_query, find, resolve};
use docsight_tables::{RulingSegment, TextSpanItem, detect_tables};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

const REPORT_SCHEMA: &str = "docsight.hotspot-report/v1";
const DEFAULT_ITERATIONS: u32 = 3;
const MAX_ITERATIONS: u32 = 9;
const MAX_RESULT_BYTES: usize = 64 * 1024 * 1024;
const DOCX_KEEP_NEXT_SMALL: usize = 1_000;
const DOCX_KEEP_NEXT_LARGE: usize = 10_000;
const CORE_PAGE_SCALE: u32 = 10_000;
const TABLE_RULING_SCALE: usize = 10_000;
const TABLE_SPAN_SCALE: usize = 10_000;
const SHARED_RESOURCE_PAGES: u32 = 1_000;
const SEMANTIC_DIFF_SCALE: usize = 1_000;
const FIND_REPEAT_COUNT: usize = 256;
const RESOLVE_PAGE_COUNT: u32 = 50;
const SPATIAL_DQL_PAGE_COUNT: u32 = 12;
const BATCH_OPERATION_COUNT: usize = 10;
const RULING_PAGE_WIDTH: f32 = 1_200.0;
const RULING_PAGE_HEIGHT: f32 = 800.0;
const UNRULED_PAGE_WIDTH: f32 = 1_500.0;
const UNRULED_PAGE_HEIGHT: f32 = 8_000.0;

#[derive(Debug)]
struct HotspotError(String);

impl Display for HotspotError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for HotspotError {}

fn hotspot_error(error: impl Display) -> HotspotError {
    HotspotError(error.to_string())
}

type HotspotResult<T> = Result<T, HotspotError>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Options {
    iterations: u32,
    output: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct HostEnvironment {
    os: &'static str,
    architecture: &'static str,
    profile: &'static str,
}

#[derive(Debug, Serialize)]
struct CaseReport {
    name: &'static str,
    iterations: u32,
    samples_ms: Vec<f64>,
    median_ms: f64,
    minimum_ms: f64,
    maximum_ms: f64,
    result_bytes: u64,
    result_sha256: String,
}

#[derive(Debug, Serialize)]
struct HotspotReport {
    schema: &'static str,
    engine: &'static str,
    host: HostEnvironment,
    cases: Vec<CaseReport>,
}

struct WorkloadMeasurement {
    measured: std::time::Duration,
    result: Vec<u8>,
}

trait Workload {
    fn measure(&mut self) -> HotspotResult<WorkloadMeasurement>;
}

struct FunctionWorkload<F> {
    function: F,
}

impl<F> Workload for FunctionWorkload<F>
where
    F: FnMut() -> HotspotResult<WorkloadMeasurement>,
{
    fn measure(&mut self) -> HotspotResult<WorkloadMeasurement> {
        (self.function)()
    }
}

struct CaseDefinition {
    name: &'static str,
    prepare: fn() -> HotspotResult<Box<dyn Workload>>,
}

const CASES: &[CaseDefinition] = &[
    CaseDefinition {
        name: "batch_warm_session_10",
        prepare: prepare_batch_warm_session,
    },
    CaseDefinition {
        name: "canonical_pages_10000",
        prepare: prepare_canonical_pages,
    },
    CaseDefinition {
        name: "coverage_pages_10000",
        prepare: prepare_coverage_pages,
    },
    CaseDefinition {
        name: "diff_visual_dirty_rects",
        prepare: prepare_diff_visual_dirty_rects,
    },
    CaseDefinition {
        name: "docx_keep_next_1000",
        prepare: prepare_keep_next_1000,
    },
    CaseDefinition {
        name: "docx_keep_next_10000",
        prepare: prepare_keep_next_10000,
    },
    CaseDefinition {
        name: "hostile_defense_suite",
        prepare: prepare_hostile_defense_suite,
    },
    CaseDefinition {
        name: "pdf_rulings_10000",
        prepare: prepare_pdf_rulings,
    },
    CaseDefinition {
        name: "pdf_shared_resources_1000",
        prepare: prepare_shared_resources,
    },
    CaseDefinition {
        name: "pdf_trace_and_proof",
        prepare: prepare_trace_and_proof,
    },
    CaseDefinition {
        name: "pdf_unruled_10000",
        prepare: prepare_pdf_unruled,
    },
    CaseDefinition {
        name: "pdf_vector_raster",
        prepare: prepare_vector_raster,
    },
    CaseDefinition {
        name: "resolve_ranked_multipage",
        prepare: prepare_resolve_ranked_multipage,
    },
    CaseDefinition {
        name: "semantic_diff_1000",
        prepare: prepare_semantic_diff,
    },
    CaseDefinition {
        name: "spatial_dql_multipage",
        prepare: prepare_spatial_dql_multipage,
    },
    CaseDefinition {
        name: "unicode_find_512",
        prepare: prepare_unicode_find,
    },
];

pub fn run(arguments: Vec<String>) -> Result<(), Box<dyn Error>> {
    let options = parse_options(arguments)?;
    let mut cases = Vec::with_capacity(CASES.len());
    for (case_index, definition) in CASES.iter().enumerate() {
        eprintln!(
            "hotspots: {}/{} {}",
            case_index + 1,
            CASES.len(),
            definition.name
        );
        let sample_capacity = usize::try_from(options.iterations)
            .map_err(|_| HotspotError("hotspot sample capacity overflow".to_owned()))?;
        let mut samples = Vec::with_capacity(sample_capacity);
        let mut expected: Option<Vec<u8>> = None;
        for _ in 0..options.iterations {
            let mut workload = (definition.prepare)()?;
            let measurement = workload.measure()?;
            if let Some(expected) = &expected
                && expected != &measurement.result
            {
                return Err(Box::new(HotspotError(format!(
                    "{} produced non-identical result bytes",
                    definition.name
                ))));
            }
            if expected.is_none() {
                expected = Some(measurement.result.clone());
            }
            samples.push(duration_ms(measurement.measured));
        }
        let result = expected
            .ok_or_else(|| HotspotError(format!("{} produced no samples", definition.name)))?;
        let mut sorted = samples.clone();
        sorted.sort_by(f64::total_cmp);
        cases.push(CaseReport {
            name: definition.name,
            iterations: options.iterations,
            samples_ms: samples,
            median_ms: median(&sorted),
            minimum_ms: sorted.first().copied().unwrap_or_default(),
            maximum_ms: sorted.last().copied().unwrap_or_default(),
            result_bytes: u64::try_from(result.len())
                .map_err(|_| HotspotError("hotspot result length overflow".to_owned()))?,
            result_sha256: sha256_hex(&result),
        });
    }
    let report = HotspotReport {
        schema: REPORT_SCHEMA,
        engine: env!("CARGO_PKG_VERSION"),
        host: HostEnvironment {
            os: std::env::consts::OS,
            architecture: std::env::consts::ARCH,
            profile: "release",
        },
        cases,
    };
    let mut bytes = serde_json::to_vec_pretty(&report)?;
    bytes.push(b'\n');
    if let Some(path) = options.output {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, &bytes)?;
    }
    io::stdout().lock().write_all(&bytes)?;
    Ok(())
}

fn parse_options(arguments: Vec<String>) -> HotspotResult<Options> {
    let mut iterations = DEFAULT_ITERATIONS;
    let mut output = None;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--iterations" => {
                index += 1;
                let raw = arguments.get(index).ok_or_else(|| {
                    HotspotError("--iterations requires a positive integer".to_owned())
                })?;
                iterations = raw.parse::<u32>().map_err(|_| {
                    HotspotError("--iterations requires a positive integer".to_owned())
                })?;
                if !(1..=MAX_ITERATIONS).contains(&iterations) {
                    return Err(HotspotError(format!(
                        "--iterations must be between 1 and {MAX_ITERATIONS}"
                    )));
                }
            }
            "--output" => {
                index += 1;
                let path = arguments
                    .get(index)
                    .ok_or_else(|| HotspotError("--output requires a path".to_owned()))?;
                output = Some(PathBuf::from(path));
            }
            argument => {
                return Err(HotspotError(format!(
                    "unknown hotspot benchmark argument: {argument}"
                )));
            }
        }
        index += 1;
    }
    Ok(Options { iterations, output })
}

fn workload<F>(function: F) -> Box<dyn Workload>
where
    F: FnMut() -> HotspotResult<WorkloadMeasurement> + 'static,
{
    Box::new(FunctionWorkload { function })
}

fn measure<T>(
    operation: impl FnOnce() -> HotspotResult<T>,
    evidence: impl FnOnce(T) -> HotspotResult<Vec<u8>>,
) -> HotspotResult<WorkloadMeasurement> {
    let start = Instant::now();
    let output = operation()?;
    let measured = start.elapsed();
    let result = evidence(output)?;
    if result.len() > MAX_RESULT_BYTES {
        return Err(HotspotError(format!(
            "hotspot result exceeded {} bytes",
            MAX_RESULT_BYTES
        )));
    }
    Ok(WorkloadMeasurement { measured, result })
}

fn prepare_canonical_pages() -> HotspotResult<Box<dyn Workload>> {
    let document = paged_document(CORE_PAGE_SCALE)?;
    Ok(workload(move || {
        measure(
            || validate_canonical(&document).map_err(hotspot_error),
            |_| {
                bounded_json(&serde_json::json!({
                    "blocks": document.blocks.len(),
                    "first_block": document.blocks.first().map(|block| block.id.to_string()),
                    "last_block": document.blocks.last().map(|block| block.id.to_string()),
                    "pages": document.pages.len(),
                    "valid": true
                }))
            },
        )
    }))
}

fn prepare_coverage_pages() -> HotspotResult<Box<dyn Workload>> {
    let (document, source) = paged_document_with_source(CORE_PAGE_SCALE)?;
    Ok(workload(move || {
        measure(
            || compute_coverage(&document, &source, None, false, 1.0).map_err(hotspot_error),
            |report| {
                if report.pages.len()
                    != usize::try_from(CORE_PAGE_SCALE).map_err(|_| {
                        HotspotError("coverage page scale conversion failed".to_owned())
                    })?
                {
                    return Err(HotspotError("coverage page count changed".to_owned()));
                }
                bounded_json(&report)
            },
        )
    }))
}

fn prepare_keep_next_1000() -> HotspotResult<Box<dyn Workload>> {
    prepare_keep_next(DOCX_KEEP_NEXT_SMALL)
}

fn prepare_keep_next_10000() -> HotspotResult<Box<dyn Workload>> {
    prepare_keep_next(DOCX_KEEP_NEXT_LARGE)
}

fn prepare_keep_next(block_count: usize) -> HotspotResult<Box<dyn Workload>> {
    let bytes = build_keep_next_docx(block_count)?;
    let source = DocumentSource::from_bytes(bytes).map_err(hotspot_error)?;
    let document = parse_docx(&source).map_err(hotspot_error)?;
    let expected = block_count
        .checked_add(1)
        .ok_or_else(|| HotspotError("keep-next document length overflow".to_owned()))?;
    if document.blocks.len() != expected {
        return Err(HotspotError(
            "keep-next parser changed block count".to_owned(),
        ));
    }
    let mut next = Some(document);
    Ok(workload(move || {
        let operation = || {
            let input = next
                .take()
                .ok_or_else(|| HotspotError("keep-next workload reused".to_owned()))?;
            layout_docx(input).map_err(hotspot_error)
        };
        measure(operation, |laid_out| {
            if laid_out.document.blocks.len() != document_block_count(block_count) {
                return Err(HotspotError(
                    "keep-next layout changed block count".to_owned(),
                ));
            }
            let keep_count = laid_out
                .document
                .blocks
                .iter()
                .filter(|block| block.flags.keep_with_next)
                .count();
            if keep_count != block_count {
                return Err(HotspotError("keep-next layout changed flags".to_owned()));
            }
            bounded_json(&*laid_out.document)
        })
    }))
}

fn document_block_count(block_count: usize) -> usize {
    block_count.saturating_add(1)
}

fn prepare_pdf_rulings() -> HotspotResult<Box<dyn Workload>> {
    let (spans, rulings) = ruled_table_input(TABLE_RULING_SCALE)?;
    Ok(workload(move || {
        measure(
            || {
                detect_tables(1, &spans, &rulings, RULING_PAGE_WIDTH, RULING_PAGE_HEIGHT)
                    .map_err(|error| HotspotError(error.to_string()))
            },
            |tables| {
                if tables.len() != 1 || tables[0].cells.len() != 256 {
                    return Err(HotspotError(
                        "ruled table detector changed shape".to_owned(),
                    ));
                }
                bounded_json(&tables)
            },
        )
    }))
}

fn prepare_pdf_unruled() -> HotspotResult<Box<dyn Workload>> {
    let spans = unruled_table_input(TABLE_SPAN_SCALE)?;
    Ok(workload(move || {
        measure(
            || {
                detect_tables(1, &spans, &[], UNRULED_PAGE_WIDTH, UNRULED_PAGE_HEIGHT)
                    .map_err(|error| HotspotError(error.to_string()))
            },
            |tables| {
                if tables.len() != 1 || tables[0].cells.len() != TABLE_SPAN_SCALE {
                    return Err(HotspotError(
                        "alignment table detector changed shape".to_owned(),
                    ));
                }
                bounded_json(&tables)
            },
        )
    }))
}

fn prepare_shared_resources() -> HotspotResult<Box<dyn Workload>> {
    let bytes = build_shared_resource_pdf(SHARED_RESOURCE_PAGES)?;
    let expected = usize::try_from(SHARED_RESOURCE_PAGES)
        .map_err(|_| HotspotError("shared-resource page scale conversion failed".to_owned()))?;
    Ok(workload(move || {
        let source = DocumentSource::from_bytes(bytes.clone()).map_err(hotspot_error)?;
        let pdf = PdfDocument::open(&source).map_err(hotspot_error)?;
        measure(
            || pdf.to_document().map_err(hotspot_error),
            |document| {
                if document.pages.len() != expected {
                    return Err(HotspotError(
                        "shared-resource page count changed".to_owned(),
                    ));
                }
                bounded_json(&document)
            },
        )
    }))
}

fn prepare_vector_raster() -> HotspotResult<Box<dyn Workload>> {
    let bytes = build_vector_pdf()?;
    Ok(workload(move || {
        let source = DocumentSource::from_bytes(bytes.clone()).map_err(hotspot_error)?;
        let pdf = PdfDocument::open(&source).map_err(hotspot_error)?;
        measure(
            || pdf.rasterize(1, 72, None).map_err(hotspot_error),
            |raster| {
                if raster.width_px != 220 || raster.height_px != 220 {
                    return Err(HotspotError("vector raster dimensions changed".to_owned()));
                }
                bounded_json(&serde_json::json!({
                    "bbox": raster.bbox,
                    "dpi": raster.dpi,
                    "height_px": raster.height_px,
                    "page": raster.page,
                    "pixel_sha256": sha256_hex(&raster.pixels),
                    "png_sha256": sha256_hex(&raster.png),
                    "warning_codes": raster.warnings.iter().map(|warning| warning.code.clone()).collect::<Vec<_>>(),
                    "width_px": raster.width_px
                }))
            },
        )
    }))
}

fn prepare_trace_and_proof() -> HotspotResult<Box<dyn Workload>> {
    let path = workspace_fixture("sample_render.pdf");
    let source = DocumentSource::open(path).map_err(hotspot_error)?;
    let document = PdfDocument::open(&source)
        .and_then(|pdf| pdf.to_document())
        .map_err(hotspot_error)?;
    let object = document
        .tables()
        .next()
        .map(|(block, _)| block.id.to_string())
        .ok_or_else(|| HotspotError("trace fixture has no table".to_owned()))?;
    let request = RenderRequest {
        target: RenderTarget::Object { id: object },
        dpi: 36,
    };
    Ok(workload(move || {
        measure(
            || {
                let trace = record_trace(&source, &request).map_err(hotspot_error)?;
                let trace_bytes = trace.to_bytes().map_err(hotspot_error)?;
                let trace_verification = verify_trace(&trace).map_err(hotspot_error)?;
                let proof_without_crop =
                    create_proof_bundle(&source, &request, false).map_err(hotspot_error)?;
                let proof_without_crop_bytes =
                    proof_without_crop.to_bytes().map_err(hotspot_error)?;
                let proof_without_crop_verification =
                    verify_proof_bundle(&proof_without_crop).map_err(hotspot_error)?;
                let proof_with_crop =
                    create_proof_bundle(&source, &request, true).map_err(hotspot_error)?;
                let proof_with_crop_bytes = proof_with_crop.to_bytes().map_err(hotspot_error)?;
                let proof_with_crop_verification =
                    verify_proof_bundle(&proof_with_crop).map_err(hotspot_error)?;
                Ok((
                    trace_bytes,
                    trace_verification,
                    proof_without_crop_bytes,
                    proof_without_crop_verification,
                    proof_with_crop_bytes,
                    proof_with_crop_verification,
                ))
            },
            |(
                trace_bytes,
                trace_verification,
                proof_without_crop_bytes,
                proof_without_crop_verification,
                proof_with_crop_bytes,
                proof_with_crop_verification,
            )| {
                bounded_json(&serde_json::json!({
                    "proof_with_crop": {
                        "bytes": proof_with_crop_bytes.len(),
                        "sha256": sha256_hex(&proof_with_crop_bytes),
                        "valid": proof_with_crop_verification.valid
                    },
                    "proof_without_crop": {
                        "bytes": proof_without_crop_bytes.len(),
                        "sha256": sha256_hex(&proof_without_crop_bytes),
                        "valid": proof_without_crop_verification.valid
                    },
                    "trace": {
                        "bytes": trace_bytes.len(),
                        "sha256": sha256_hex(&trace_bytes),
                        "valid": trace_verification.valid
                    }
                }))
            },
        )
    }))
}

fn prepare_semantic_diff() -> HotspotResult<Box<dyn Workload>> {
    let (before, after) = build_semantic_diff_pair()?;
    Ok(workload(move || {
        measure(
            || diff_semantic(&before, &after).map_err(hotspot_error),
            |outcome| {
                let diff = outcome.semantic;
                if diff.lineage.is_empty()
                    || diff.lineage_ambiguous == 0
                    || !diff
                        .lineage
                        .iter()
                        .any(|record| record.candidates.len() >= 2)
                    || diff.paragraphs.moved == 0
                    || diff.paragraphs.modified == 0
                    || diff.paragraphs.added == 0
                    || diff.paragraphs.removed == 0
                    || diff.tables.modified == 0
                    || diff.tables.moved == 0
                {
                    return Err(HotspotError(
                        "semantic diff benchmark lost lineage coverage".to_owned(),
                    ));
                }
                bounded_json(&diff)
            },
        )
    }))
}

fn prepare_unicode_find() -> HotspotResult<Box<dyn Workload>> {
    let unit = format!("İ·i\u{307}·{}", "Λ".repeat(240));
    let text = unit.repeat(FIND_REPEAT_COUNT);
    let document = text_document(&text)?;
    let request = FindRequest {
        pattern: "i\u{307}".to_owned(),
        mode: FindMode::Literal,
        ignore_case: true,
        kinds: Default::default(),
        pages: None,
        region: None,
    };
    let expected = FIND_REPEAT_COUNT
        .checked_mul(2)
        .ok_or_else(|| HotspotError("Unicode find match count overflow".to_owned()))?;
    Ok(workload(move || {
        measure(
            || find(&document, &request).map_err(hotspot_error),
            |result| {
                if result.total_matches != expected || result.matches.len() != expected {
                    return Err(HotspotError("Unicode find match count changed".to_owned()));
                }
                bounded_json(&result)
            },
        )
    }))
}

fn prepare_batch_warm_session() -> HotspotResult<Box<dyn Workload>> {
    let binary = sibling_docsight_binary()?;
    let fixture = workspace_fixture("sample_tables.docx");
    let path = fixture
        .to_str()
        .ok_or_else(|| HotspotError("batch fixture path is not UTF-8".to_owned()))?
        .to_owned();
    let commands = [
        serde_json::json!({"id": 1, "command": "inspect", "args": {"path": path}}),
        serde_json::json!({"id": 2, "command": "overview", "args": {"path": path}}),
        serde_json::json!({"id": 3, "command": "tables", "args": {"path": path}}),
        serde_json::json!({"id": 4, "command": "text", "args": {"path": path, "max_items": 20}}),
        serde_json::json!({"id": 5, "command": "find", "args": {"path": path, "pattern": "Col 1"}}),
        serde_json::json!({"id": 6, "command": "outline", "args": {"path": path}}),
        serde_json::json!({"id": 7, "command": "focus", "args": {"path": path, "pages": "1..1"}}),
        serde_json::json!({"id": 8, "command": "peek", "args": {"path": path, "page": 1}}),
        serde_json::json!({"id": 9, "command": "resolve", "args": {"path": path, "text": "Col 1", "kind": "table"}}),
        serde_json::json!({"id": 10, "command": "images", "args": {"path": path}}),
    ];
    if commands.len() != BATCH_OPERATION_COUNT {
        return Err(HotspotError("batch command list count mismatch".to_owned()));
    }
    let mut payload = String::new();
    for command in commands {
        payload.push_str(&serde_json::to_string(&command).map_err(hotspot_error)?);
        payload.push('\n');
    }
    Ok(workload(move || {
        measure(
            || {
                let mut child = Command::new(&binary)
                    .args(["--agent", "batch"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(hotspot_error)?;
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(payload.as_bytes()).map_err(hotspot_error)?;
                }
                let output = child.wait_with_output().map_err(hotspot_error)?;
                if !output.status.success() {
                    return Err(HotspotError(format!(
                        "batch warm session failed: {}",
                        String::from_utf8_lossy(&output.stderr)
                    )));
                }
                Ok(output.stdout)
            },
            |stdout| {
                let text = std::str::from_utf8(&stdout).map_err(hotspot_error)?;
                let mut lines = Vec::with_capacity(BATCH_OPERATION_COUNT);
                for line in text.lines().filter(|line| !line.trim().is_empty()) {
                    let parsed: serde_json::Value =
                        serde_json::from_str(line).map_err(hotspot_error)?;
                    if parsed.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
                        return Err(HotspotError(format!(
                            "batch warm session returned error line: {line}"
                        )));
                    }
                    lines.push(parsed);
                }
                if lines.len() != BATCH_OPERATION_COUNT {
                    return Err(HotspotError(format!(
                        "batch warm session returned {} lines instead of {BATCH_OPERATION_COUNT}",
                        lines.len()
                    )));
                }
                bounded_json(&lines)
            },
        )
    }))
}

fn prepare_diff_visual_dirty_rects() -> HotspotResult<Box<dyn Workload>> {
    let before_bytes = build_visual_diff_pdf(0.0)?;
    let after_bytes = build_visual_diff_pdf(40.0)?;
    let source_before = DocumentSource::from_bytes(before_bytes).map_err(hotspot_error)?;
    let source_after = DocumentSource::from_bytes(after_bytes).map_err(hotspot_error)?;
    let doc_before = PdfDocument::open(&source_before)
        .and_then(|pdf| pdf.to_document())
        .map_err(hotspot_error)?;
    let doc_after = PdfDocument::open(&source_after)
        .and_then(|pdf| pdf.to_document())
        .map_err(hotspot_error)?;
    Ok(workload(move || {
        measure(
            || {
                diff_visual(
                    &source_before,
                    &source_after,
                    &doc_before,
                    &doc_after,
                    72,
                    8,
                    false,
                )
                .map_err(hotspot_error)
            },
            |visual| {
                let dirty_count: usize = visual
                    .page_diffs
                    .iter()
                    .map(|page| page.dirty_regions.len())
                    .sum();
                if visual.layout_changed_pages == 0 || dirty_count == 0 {
                    return Err(HotspotError(
                        "visual diff produced no changed pages or dirty regions".to_owned(),
                    ));
                }
                bounded_json(&visual)
            },
        )
    }))
}

fn prepare_hostile_defense_suite() -> HotspotResult<Box<dyn Workload>> {
    let traversal_docx = build_traversal_docx()?;
    let malformed_pdf = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\nxref\n0 2\n0000000000 65535 f \n0000099999 00000 n \ntrailer\n<< /Size 2 /Root 1 0 R >>\nstartxref\n52\n%%EOF\n".to_vec();
    let doc = text_document("hostile query subject")?;
    let deep_dql = format!("{}paragraph{}", "(".repeat(80), ")".repeat(80));
    let invalid_regex = "(".repeat(200);
    Ok(workload(move || {
        measure(
            || {
                let traversal_source =
                    DocumentSource::from_bytes(traversal_docx.clone()).map_err(hotspot_error)?;
                let traversal_rejected = parse_docx(&traversal_source).is_err();
                let malformed_pdf_rejected = DocumentSource::from_bytes(malformed_pdf.clone())
                    .and_then(|source| PdfDocument::open(&source))
                    .is_err();
                let deep_dql_rejected = execute_spatial_query(&doc, &deep_dql).is_err();
                let invalid_regex_rejected = find(
                    &doc,
                    &FindRequest {
                        pattern: invalid_regex.clone(),
                        mode: FindMode::Regex,
                        ignore_case: false,
                        kinds: Default::default(),
                        pages: None,
                        region: None,
                    },
                )
                .is_err();
                Ok((
                    traversal_rejected,
                    malformed_pdf_rejected,
                    deep_dql_rejected,
                    invalid_regex_rejected,
                ))
            },
            |(
                traversal_rejected,
                malformed_pdf_rejected,
                deep_dql_rejected,
                invalid_regex_rejected,
            )| {
                if !traversal_rejected
                    || !malformed_pdf_rejected
                    || !deep_dql_rejected
                    || !invalid_regex_rejected
                {
                    return Err(HotspotError(
                        "hostile defense suite allowed an invalid input".to_owned(),
                    ));
                }
                bounded_json(&serde_json::json!({
                    "deep_dql_rejected": deep_dql_rejected,
                    "invalid_regex_rejected": invalid_regex_rejected,
                    "malformed_pdf_rejected": malformed_pdf_rejected,
                    "traversal_rejected": traversal_rejected
                }))
            },
        )
    }))
}

fn prepare_resolve_ranked_multipage() -> HotspotResult<Box<dyn Workload>> {
    let document = build_resolve_multipage_document(RESOLVE_PAGE_COUNT)?;
    Ok(workload(move || {
        measure(
            || resolve(&document, "regional ledger balance", None, None).map_err(hotspot_error),
            |result| {
                if result.candidates.len() < 2 {
                    return Err(HotspotError(
                        "resolve benchmark returned fewer than two ranked candidates".to_owned(),
                    ));
                }
                bounded_json(&result)
            },
        )
    }))
}

fn prepare_spatial_dql_multipage() -> HotspotResult<Box<dyn Workload>> {
    let document = build_spatial_dql_document(SPATIAL_DQL_PAGE_COUNT)?;
    let query = format!(
        "page[1..{SPATIAL_DQL_PAGE_COUNT}] (table_cell matches(\"ledger\") overlaps(paragraph) OR (paragraph matches(\"summary\") AND NOT paragraph contains(\"excluded\")))"
    );
    Ok(workload(move || {
        measure(
            || execute_spatial_query(&document, &query).map_err(hotspot_error),
            |execution| {
                if execution.result.total_matches == 0 {
                    return Err(HotspotError(
                        "spatial DQL benchmark returned no matches".to_owned(),
                    ));
                }
                bounded_json(&execution.result)
            },
        )
    }))
}

fn sibling_docsight_binary() -> HotspotResult<PathBuf> {
    let current = std::env::current_exe().map_err(hotspot_error)?;
    let directory = current
        .parent()
        .ok_or_else(|| HotspotError("hotspot runner has no binary directory".to_owned()))?;
    let name = if cfg!(windows) {
        "docsight.exe"
    } else {
        "docsight"
    };
    let binary = directory.join(name);
    if !binary.is_file() {
        return Err(HotspotError(format!(
            "docsight binary is missing next to hotspot runner: {}",
            binary.display()
        )));
    }
    Ok(binary)
}

fn build_visual_diff_pdf(shift_pt: f32) -> HotspotResult<Vec<u8>> {
    let page_1 =
        stream_object(b"0.1 0.1 0.1 rg 40 120 120 40 re f 0.3 0.3 0.3 RG 2 w 40 60 m 240 60 l S");
    let page_2_content = format!(
        "0.2 0.3 0.6 rg {} {} 140 48 re f 0.8 0.2 0.2 RG 3 w {} {} m {} {} l S",
        40.0 + shift_pt * 0.75,
        120.0 + shift_pt,
        40.0 + shift_pt * 0.75,
        110.0 + shift_pt,
        180.0 + shift_pt * 0.75,
        178.0 + shift_pt,
    );
    let page_2 = stream_object(page_2_content.as_bytes());
    assemble_pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 320 320] /Resources << >> /Contents 5 0 R >>"
            .to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 320 320] /Resources << >> /Contents 6 0 R >>"
            .to_vec(),
        page_1,
        page_2,
    ])
}

fn build_traversal_docx() -> HotspotResult<Vec<u8>> {
    let cursor = io::Cursor::new(Vec::new());
    let mut zip = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    zip.start_file("[Content_Types].xml", options)
        .map_err(hotspot_error)?;
    zip.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
    )
    .map_err(hotspot_error)?;
    zip.start_file("_rels/.rels", options)
        .map_err(hotspot_error)?;
    zip.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
    )
    .map_err(hotspot_error)?;
    zip.start_file("word/document.xml", options)
        .map_err(hotspot_error)?;
    zip.write_all(
        br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>body</w:t></w:r></w:p></w:body></w:document>"#,
    )
    .map_err(hotspot_error)?;
    zip.start_file("../evil.xml", options)
        .map_err(hotspot_error)?;
    zip.write_all(b"<evil/>").map_err(hotspot_error)?;
    zip.finish()
        .map(|cursor| cursor.into_inner())
        .map_err(hotspot_error)
}

fn build_resolve_multipage_document(page_count: u32) -> HotspotResult<Document> {
    let digest = "5".repeat(64);
    let mut pages = Vec::with_capacity(usize::try_from(page_count).map_err(hotspot_error)?);
    let mut blocks = Vec::new();
    let mut order = 1_u32;
    for page in 1..=page_count {
        let mut block_ids = Vec::with_capacity(5);
        for slot in 0..5_u32 {
            let path = format!("/body/p[{page}]/s[{slot}]");
            let id = ObjectId::new("p", &digest, &path).map_err(hotspot_error)?;
            let text = match slot {
                0 => format!("regional ledger balance overview page {page}"),
                1 => format!("quarterly ledger audit statement page {page}"),
                2 => format!("regional depot balance summary page {page}"),
                3 => format!("operational inventory notes page {page}"),
                _ => format!("archive appendix record page {page}"),
            };
            blocks.push(paragraph_block(
                id,
                page,
                order,
                40.0 + f32::from(slot as u16) * 28.0,
                &path,
                &text,
            )?);
            block_ids.push(id);
            order = order.saturating_add(1);
        }
        pages.push(Page {
            number: page,
            width_pt: 595.0,
            height_pt: 842.0,
            rotation: 0,
            user_unit: 1.0,
            section_index: Some(1),
            block_ids,
            continued_block_ids: Vec::new(),
            overlays: Vec::new(),
        });
    }
    wrap_multipage_document("resolve_multi", digest, pages, blocks)
}

fn build_spatial_dql_document(page_count: u32) -> HotspotResult<Document> {
    let digest = "6".repeat(64);
    let mut pages = Vec::with_capacity(usize::try_from(page_count).map_err(hotspot_error)?);
    let mut blocks = Vec::new();
    let mut order = 1_u32;
    for page in 1..=page_count {
        let mut block_ids = Vec::with_capacity(4);
        let tbl_path = format!("/body/tbl[{page}]");
        let tbl_id = ObjectId::new("tbl", &digest, &tbl_path).map_err(hotspot_error)?;
        let cell_0 = TableCell {
            id: ObjectId::new("cell", &digest, &format!("{tbl_path}/r0c0"))
                .map_err(hotspot_error)?,
            row: 0,
            column: 0,
            row_span: 1,
            column_span: 1,
            bbox: Some(Rect::new(50.0, 100.0, 200.0, 130.0).map_err(hotspot_error)?),
            page: Some(page),
            continuations: Vec::new(),
            format: Default::default(),
            text: format!("ledger total page {page}"),
            blocks: Vec::new(),
            source: SourceSpan::new(format!("{tbl_path}/r0c0")),
        };
        let cell_1 = TableCell {
            id: ObjectId::new("cell", &digest, &format!("{tbl_path}/r0c1"))
                .map_err(hotspot_error)?,
            row: 0,
            column: 1,
            row_span: 1,
            column_span: 1,
            bbox: Some(Rect::new(200.0, 100.0, 350.0, 130.0).map_err(hotspot_error)?),
            page: Some(page),
            continuations: Vec::new(),
            format: Default::default(),
            text: format!("region west page {page}"),
            blocks: Vec::new(),
            source: SourceSpan::new(format!("{tbl_path}/r0c1")),
        };
        blocks.push(Block {
            id: tbl_id,
            kind: BlockKind::Table,
            page: Some(page),
            bbox: Some(Rect::new(50.0, 100.0, 350.0, 130.0).map_err(hotspot_error)?),
            z_index: 0,
            reading_order: order,
            source: SourceSpan::new(tbl_path),
            confidence: 1.0,
            flags: LayoutFlags::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: BlockContent::Table(TableBlock {
                rows: 1,
                columns: 2,
                header_rows: 1,
                cells: vec![cell_0, cell_1],
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            }),
        });
        block_ids.push(tbl_id);
        order = order.saturating_add(1);

        let overlap_path = format!("/body/p[{page}]/overlap");
        let overlap_id = ObjectId::new("p", &digest, &overlap_path).map_err(hotspot_error)?;
        blocks.push(Block {
            id: overlap_id,
            kind: BlockKind::Paragraph,
            page: Some(page),
            bbox: Some(Rect::new(60.0, 105.0, 190.0, 125.0).map_err(hotspot_error)?),
            z_index: 1,
            reading_order: order,
            source: SourceSpan::new(overlap_path),
            confidence: 1.0,
            flags: LayoutFlags::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: BlockContent::Paragraph(ParagraphBlock {
                text: format!("overlay annotation page {page}"),
                style_id: None,
            }),
        });
        block_ids.push(overlap_id);
        order = order.saturating_add(1);

        let summary_path = format!("/body/p[{page}]/summary");
        let summary_id = ObjectId::new("p", &digest, &summary_path).map_err(hotspot_error)?;
        blocks.push(paragraph_block(
            summary_id,
            page,
            order,
            200.0,
            &summary_path,
            &format!("summary report page {page}"),
        )?);
        block_ids.push(summary_id);
        order = order.saturating_add(1);

        let excluded_path = format!("/body/p[{page}]/excluded");
        let excluded_id = ObjectId::new("p", &digest, &excluded_path).map_err(hotspot_error)?;
        blocks.push(paragraph_block(
            excluded_id,
            page,
            order,
            240.0,
            &excluded_path,
            &format!("summary excluded page {page}"),
        )?);
        block_ids.push(excluded_id);
        order = order.saturating_add(1);

        pages.push(Page {
            number: page,
            width_pt: 595.0,
            height_pt: 842.0,
            rotation: 0,
            user_unit: 1.0,
            section_index: Some(1),
            block_ids,
            continued_block_ids: Vec::new(),
            overlays: Vec::new(),
        });
    }
    wrap_multipage_document("dql_multi", digest, pages, blocks)
}

fn wrap_multipage_document(
    name: &str,
    digest: String,
    pages: Vec<Page>,
    blocks: Vec<Block>,
) -> HotspotResult<Document> {
    let last_block_id = blocks
        .last()
        .map(|block| block.id)
        .ok_or_else(|| HotspotError("multipage document has no blocks".to_owned()))?;
    Ok(Document {
        version: IrVersion::current(),
        id: format!("doc_{name}"),
        sha256: digest.clone(),
        format: DocumentFormat::Docx,
        size_bytes: 1,
        metadata: DocumentMetadata::default(),
        styles: Vec::new(),
        sections: vec![Section {
            id: ObjectId::new("sec", &digest, "/body/sect[1]").map_err(hotspot_error)?,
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
            last_block_id: Some(last_block_id),
        }],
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

fn paged_document(page_count: u32) -> HotspotResult<Document> {
    Ok(paged_document_with_source(page_count)?.0)
}

fn paged_document_with_source(page_count: u32) -> HotspotResult<(Document, DocumentSource)> {
    let digest = "1".repeat(64);
    let capacity = usize::try_from(page_count)
        .map_err(|_| HotspotError("paged document capacity overflow".to_owned()))?;
    let mut blocks = Vec::with_capacity(capacity);
    let mut pages = Vec::with_capacity(capacity);
    for page in 1..=page_count {
        let path = format!("/body/p[{page}]");
        let id = ObjectId::new("p", &digest, &path).map_err(hotspot_error)?;
        blocks.push(paragraph_block(
            id,
            page,
            page,
            50.0,
            &path,
            &format!("page {page}"),
        )?);
        pages.push(Page {
            number: page,
            width_pt: 595.0,
            height_pt: 842.0,
            rotation: 0,
            user_unit: 1.0,
            section_index: Some(1),
            block_ids: vec![id],
            continued_block_ids: Vec::new(),
            overlays: Vec::new(),
        });
    }
    let last_block_id = blocks
        .last()
        .map(|block| block.id)
        .ok_or_else(|| HotspotError("paged document has no blocks".to_owned()))?;
    let document = Document {
        version: IrVersion::current(),
        id: "doc_1234567890ab".to_owned(),
        sha256: digest,
        format: DocumentFormat::Docx,
        size_bytes: 1,
        metadata: DocumentMetadata::default(),
        styles: Vec::new(),
        sections: vec![Section {
            id: ObjectId::new("sec", &"1".repeat(64), "/body/sect[1]").map_err(hotspot_error)?,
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
            last_block_id: Some(last_block_id),
        }],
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
    };
    let source =
        DocumentSource::open(workspace_fixture("sample_headings.docx")).map_err(hotspot_error)?;
    Ok((document, source))
}

fn build_semantic_diff_pair() -> HotspotResult<(Document, Document)> {
    let before_digest = "2".repeat(64);
    let after_digest = "3".repeat(64);
    let mut before_blocks = Vec::with_capacity(SEMANTIC_DIFF_SCALE);
    let mut after_blocks = Vec::with_capacity(SEMANTIC_DIFF_SCALE);

    let push_para =
        |blocks: &mut Vec<Block>, digest: &str, side: &str, text: String| -> HotspotResult<()> {
            let index = blocks.len() + 1;
            let path = format!("/{side}/p[{index}]");
            let order = u32::try_from(index)
                .map_err(|_| HotspotError("side document order overflow".to_owned()))?;
            blocks.push(paragraph_block(
                ObjectId::new("p", digest, &path).map_err(hotspot_error)?,
                1,
                order,
                0.0,
                &path,
                &text,
            )?);
            Ok(())
        };

    for index in 0..600_usize {
        let text = format!("ledger item-{index:04} verified by regional desk");
        push_para(&mut before_blocks, &before_digest, "before", text.clone())?;
        push_para(&mut after_blocks, &after_digest, "after", text)?;
    }

    let moved: Vec<String> = (600..760_usize)
        .map(|index| format!("dispatch entry-{index:04} assigned to depot carrier"))
        .collect();
    for text in &moved {
        push_para(&mut before_blocks, &before_digest, "before", text.clone())?;
    }
    for text in moved.iter().rev().take(40).chain(moved.iter().take(120)) {
        push_para(&mut after_blocks, &after_digest, "after", text.clone())?;
    }

    for index in 760..920_usize {
        push_para(
            &mut before_blocks,
            &before_digest,
            "before",
            format!("summary record-{index:04} reviewed balance totals for quarter close"),
        )?;
        push_para(
            &mut after_blocks,
            &after_digest,
            "after",
            format!("summary record-{index:04} approved balance totals for quarter close"),
        )?;
    }

    for group in 0..10_usize {
        let heading = format!("regional ledger section-{group:02}");
        for _ in 0..2 {
            let index = before_blocks.len() + 1;
            let path = format!("/before/h[{index}]");
            let order = u32::try_from(index)
                .map_err(|_| HotspotError("side document heading order overflow".to_owned()))?;
            before_blocks.push(Block {
                id: ObjectId::new("h", &before_digest, &path).map_err(hotspot_error)?,
                kind: BlockKind::Heading,
                page: Some(1),
                bbox: Some(Rect::new(50.0, 10.0, 500.0, 26.0).map_err(hotspot_error)?),
                z_index: 0,
                reading_order: order,
                source: SourceSpan::new(path),
                confidence: 1.0,
                flags: LayoutFlags::default(),
                format: Default::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Heading(HeadingBlock {
                    level: 2,
                    text: heading.clone(),
                    style_id: None,
                }),
            });
        }
        for _ in 0..3 {
            let index = after_blocks.len() + 1;
            let path = format!("/after/h[{index}]");
            let order = u32::try_from(index)
                .map_err(|_| HotspotError("side document heading order overflow".to_owned()))?;
            after_blocks.push(Block {
                id: ObjectId::new("h", &after_digest, &path).map_err(hotspot_error)?,
                kind: BlockKind::Heading,
                page: Some(1),
                bbox: Some(Rect::new(50.0, 10.0, 500.0, 26.0).map_err(hotspot_error)?),
                z_index: 0,
                reading_order: order,
                source: SourceSpan::new(path),
                confidence: 1.0,
                flags: LayoutFlags::default(),
                format: Default::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Heading(HeadingBlock {
                    level: 2,
                    text: heading.clone(),
                    style_id: None,
                }),
            });
        }
    }

    for group in 0..10_usize {
        let clause = format!("standard disclosure clause-{group:02} applies to all offices");
        for _ in 0..2 {
            push_para(&mut before_blocks, &before_digest, "before", clause.clone())?;
        }
        for _ in 0..3 {
            push_para(&mut after_blocks, &after_digest, "after", clause.clone())?;
        }
    }

    for index in 0..40_usize {
        push_para(
            &mut before_blocks,
            &before_digest,
            "before",
            format!("archived catalog line-{index:04} closed out"),
        )?;
    }
    for index in 0..30_usize {
        push_para(
            &mut after_blocks,
            &after_digest,
            "after",
            format!("new catalog line-{index:04} awaiting review"),
        )?;
    }

    type TableCellSpec = (u32, u32, u32, u32, String);
    let push_table = |blocks: &mut Vec<Block>,
                      digest: &str,
                      side: &str,
                      rows: u32,
                      columns: u32,
                      cells: Vec<TableCellSpec>|
     -> HotspotResult<()> {
        let index = blocks.len() + 1;
        let path = format!("/{side}/tbl[{index}]");
        let order = u32::try_from(index)
            .map_err(|_| HotspotError("side document table order overflow".to_owned()))?;
        let table_cells = cells
            .into_iter()
            .map(|(row, column, row_span, column_span, text)| {
                Ok(TableCell {
                    id: ObjectId::new("cell", digest, &format!("{path}/r{row}c{column}"))
                        .map_err(hotspot_error)?,
                    row,
                    column,
                    row_span,
                    column_span,
                    bbox: None,
                    page: Some(1),
                    continuations: Vec::new(),
                    format: Default::default(),
                    text,
                    blocks: Vec::new(),
                    source: SourceSpan::new(format!("{path}/r{row}c{column}")),
                })
            })
            .collect::<HotspotResult<Vec<_>>>()?;
        blocks.push(Block {
            id: ObjectId::new("tbl", digest, &path).map_err(hotspot_error)?,
            kind: BlockKind::Table,
            page: Some(1),
            bbox: Some(Rect::new(50.0, 20.0, 500.0, 120.0).map_err(hotspot_error)?),
            z_index: 0,
            reading_order: order,
            source: SourceSpan::new(path),
            confidence: 1.0,
            flags: LayoutFlags::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: BlockContent::Table(TableBlock {
                rows,
                columns,
                header_rows: 1,
                cells: table_cells,
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            }),
        });
        Ok(())
    };

    for index in 0..10_usize {
        let cells = vec![
            (0, 0, 1, 1, format!("key-{index:02}")),
            (0, 1, 1, 1, format!("val-{index:02}")),
            (1, 0, 1, 1, format!("unit-{index:02}")),
            (1, 1, 1, 1, format!("count-{index:02}")),
        ];
        push_table(
            &mut before_blocks,
            &before_digest,
            "before",
            2,
            2,
            cells.clone(),
        )?;
        push_table(&mut after_blocks, &after_digest, "after", 2, 2, cells)?;
    }
    let moved_tables: Vec<Vec<TableCellSpec>> = (10..15_usize)
        .map(|index| {
            vec![
                (0, 0, 1, 1, format!("moved-k-{index:02}")),
                (0, 1, 1, 1, format!("moved-v-{index:02}")),
            ]
        })
        .collect();
    for cells in &moved_tables {
        push_table(
            &mut before_blocks,
            &before_digest,
            "before",
            1,
            2,
            cells.clone(),
        )?;
    }
    for cells in moved_tables.iter().rev() {
        push_table(
            &mut after_blocks,
            &after_digest,
            "after",
            1,
            2,
            cells.clone(),
        )?;
    }
    for index in 15..20_usize {
        push_table(
            &mut before_blocks,
            &before_digest,
            "before",
            2,
            2,
            vec![
                (0, 0, 1, 1, format!("mod-k-{index:02}")),
                (0, 1, 1, 1, format!("mod-v-{index:02}")),
                (1, 0, 1, 1, format!("mod-u-{index:02}")),
                (1, 1, 1, 1, "100".to_owned()),
            ],
        )?;
        push_table(
            &mut after_blocks,
            &after_digest,
            "after",
            2,
            2,
            vec![
                (0, 0, 1, 1, format!("mod-k-{index:02}")),
                (0, 1, 1, 2, format!("mod-v-{index:02}")),
                (1, 0, 1, 1, format!("mod-u-{index:02}")),
                (1, 1, 1, 1, "105".to_owned()),
            ],
        )?;
    }

    Ok((
        wrap_side_document("before", before_digest, before_blocks)?,
        wrap_side_document("after", after_digest, after_blocks)?,
    ))
}

fn wrap_side_document(side: &str, digest: String, blocks: Vec<Block>) -> HotspotResult<Document> {
    let last_block_id = blocks
        .last()
        .map(|block| block.id)
        .ok_or_else(|| HotspotError("side document has no blocks".to_owned()))?;
    Ok(Document {
        version: IrVersion::current(),
        id: format!("doc_{}", side),
        sha256: digest.clone(),
        format: DocumentFormat::Docx,
        size_bytes: 1,
        metadata: DocumentMetadata::default(),
        styles: Vec::new(),
        sections: vec![Section {
            id: ObjectId::new("sec", &digest, &format!("/{side}/sect[1]"))
                .map_err(hotspot_error)?,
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
            last_block_id: Some(last_block_id),
        }],
        pages: vec![Page {
            number: 1,
            width_pt: 595.0,
            height_pt: 842.0,
            rotation: 0,
            user_unit: 1.0,
            section_index: Some(1),
            block_ids: blocks.iter().map(|block| block.id).collect(),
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

fn text_document(text: &str) -> HotspotResult<Document> {
    let digest = "4".repeat(64);
    let id = ObjectId::new("p", &digest, "/body/p[1]").map_err(hotspot_error)?;
    let block = paragraph_block(id, 1, 1, 50.0, "/body/p[1]", text)?;
    Ok(Document {
        version: IrVersion::current(),
        id: "doc_1234567890ab".to_owned(),
        sha256: digest.clone(),
        format: DocumentFormat::Docx,
        size_bytes: u64::try_from(text.len())
            .map_err(|_| HotspotError("text document size overflow".to_owned()))?,
        metadata: DocumentMetadata::default(),
        styles: Vec::new(),
        sections: vec![Section {
            id: ObjectId::new("sec", &digest, "/body/sect[1]").map_err(hotspot_error)?,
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
            last_block_id: Some(id),
        }],
        pages: vec![Page {
            number: 1,
            width_pt: 595.0,
            height_pt: 842.0,
            rotation: 0,
            user_unit: 1.0,
            section_index: Some(1),
            block_ids: vec![id],
            continued_block_ids: Vec::new(),
            overlays: Vec::new(),
        }],
        blocks: vec![block],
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

fn paragraph_block(
    id: ObjectId,
    page: u32,
    reading_order: u32,
    y0: f32,
    path: &str,
    text: &str,
) -> HotspotResult<Block> {
    Ok(Block {
        id,
        kind: BlockKind::Paragraph,
        page: Some(page),
        bbox: Some(Rect::new(50.0, y0, 545.0, y0 + 12.0).map_err(hotspot_error)?),
        z_index: 0,
        reading_order,
        source: SourceSpan::new(path),
        confidence: 1.0,
        flags: LayoutFlags::default(),
        format: Default::default(),
        continuations: Vec::new(),
        inline_runs: Vec::new(),
        content: BlockContent::Paragraph(ParagraphBlock {
            text: text.to_owned(),
            style_id: None,
        }),
    })
}

fn coordinate(value: u32) -> HotspotResult<f32> {
    let value = u16::try_from(value)
        .map_err(|_| HotspotError("benchmark coordinate overflow".to_owned()))?;
    Ok(f32::from(value))
}

fn ruled_table_input(
    target_rulings: usize,
) -> HotspotResult<(Vec<TextSpanItem>, Vec<RulingSegment>)> {
    let rows = 16_u32;
    let columns = 16_u32;
    let mut rulings = Vec::with_capacity(target_rulings);
    for row in 0..=rows {
        let y = 20.0 + coordinate(row)? * 22.5;
        rulings.push(RulingSegment {
            x0: 20.0,
            y0: y,
            x1: 380.0,
            y1: y,
        });
    }
    for column in 0..=columns {
        let x = 20.0 + coordinate(column)? * 22.5;
        rulings.push(RulingSegment {
            x0: x,
            y0: 20.0,
            x1: x,
            y1: 380.0,
        });
    }
    let mut extra_index = 0_u32;
    while rulings.len() < target_rulings {
        let col = extra_index % 100;
        let row = extra_index / 100;
        let x0 = 420.0 + coordinate(col)? * 6.0;
        let y0 = 20.0 + coordinate(row)? * 6.0;
        rulings.push(RulingSegment {
            x0,
            y0,
            x1: x0 + 2.0,
            y1: y0,
        });
        extra_index = extra_index
            .checked_add(1)
            .ok_or_else(|| HotspotError("ruling segment index overflow".to_owned()))?;
    }
    if rulings.len() != target_rulings {
        return Err(HotspotError("ruling scale construction failed".to_owned()));
    }
    let span_count = usize::try_from(
        rows.checked_mul(columns)
            .ok_or_else(|| HotspotError("ruled table cell count overflow".to_owned()))?,
    )
    .map_err(|_| HotspotError("ruled table cell count conversion failed".to_owned()))?;
    let mut spans = Vec::with_capacity(span_count);
    for row in 0..rows {
        for column in 0..columns {
            let x0 = 22.5 + coordinate(column)? * 22.5;
            let y0 = 22.5 + coordinate(row)? * 22.5;
            spans.push(TextSpanItem {
                text: format!("r{row:02}c{column:02}"),
                bbox: Rect::new(x0, y0, x0 + 18.0, y0 + 10.0).map_err(hotspot_error)?,
                font_size: 6.0,
                bold: false,
            });
        }
    }
    Ok((spans, rulings))
}

fn unruled_table_input(target_spans: usize) -> HotspotResult<Vec<TextSpanItem>> {
    const COLUMN_WIDTHS: [f32; 20] = [
        38.0, 62.0, 46.0, 84.0, 52.0, 70.0, 40.0, 58.0, 92.0, 44.0, 66.0, 48.0, 76.0, 54.0, 60.0,
        42.0, 80.0, 50.0, 64.0, 48.0,
    ];
    const COLUMN_GAPS: [f32; 20] = [
        10.0, 14.0, 8.0, 16.0, 12.0, 18.0, 9.0, 15.0, 11.0, 13.0, 17.0, 10.0, 14.0, 12.0, 16.0,
        9.0, 15.0, 11.0, 13.0, 10.0,
    ];
    const ROW_STEPS: [f32; 5] = [11.0, 13.5, 16.0, 12.0, 14.5];
    const FONT_SIZES: [f32; 4] = [7.0, 8.0, 8.5, 7.5];

    let column_count = COLUMN_WIDTHS.len();
    let row_count = target_spans / column_count;
    let rows = u32::try_from(row_count)
        .map_err(|_| HotspotError("unruled table scale conversion failed".to_owned()))?;
    if row_count.checked_mul(column_count) != Some(target_spans) {
        return Err(HotspotError(
            "unruled table scale is not rectangular".to_owned(),
        ));
    }
    let mut column_starts = [0.0_f32; 20];
    let mut cursor_x = 12.0_f32;
    for col in 0..column_count {
        column_starts[col] = cursor_x;
        cursor_x += COLUMN_WIDTHS[col] + COLUMN_GAPS[col];
    }
    let mut spans = Vec::with_capacity(target_spans);
    let mut y0 = 12.0_f32;
    for row in 0..rows {
        let row_index = usize::try_from(row)
            .map_err(|_| HotspotError("unruled row index overflow".to_owned()))?;
        let font_size = FONT_SIZES[row_index % FONT_SIZES.len()];
        let bold = row % 25 == 0;
        for (column, &width) in COLUMN_WIDTHS.iter().enumerate() {
            let x0 = column_starts[column];
            let trimmed_width = (width - ((row_index + column) % 3) as f32 * 4.0).max(16.0);
            let text = match column % 3 {
                0 => format!("item {row:03}"),
                1 => format!("north depot {row:03}"),
                _ => format!("r{row:03} c{column:02}"),
            };
            spans.push(TextSpanItem {
                text,
                bbox: Rect::new(x0, y0, x0 + trimmed_width, y0 + font_size)
                    .map_err(hotspot_error)?,
                font_size,
                bold,
            });
        }
        y0 += ROW_STEPS[row_index % ROW_STEPS.len()];
    }
    Ok(spans)
}

fn build_keep_next_docx(block_count: usize) -> HotspotResult<Vec<u8>> {
    let capacity = block_count
        .checked_mul(96)
        .ok_or_else(|| HotspotError("keep-next XML capacity overflow".to_owned()))?;
    let mut body = String::with_capacity(capacity);
    for index in 0..block_count {
        body.push_str("<w:p><w:pPr><w:keepNext/></w:pPr><w:r><w:t>");
        body.push_str(&format!("Keep chain {index:05}"));
        body.push_str("</w:t></w:r></w:p>");
    }
    body.push_str("<w:p><w:r><w:t>Chain terminator</w:t></w:r></w:p>");
    let document_xml = format!(
        "<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>{body}<w:sectPr><w:pgSz w:w=\"11906\" w:h=\"16838\"/><w:pgMar w:top=\"1440\" w:right=\"1440\" w:bottom=\"1440\" w:left=\"1440\"/></w:sectPr></w:body></w:document>"
    );
    build_docx(document_xml.as_bytes())
}

fn build_docx(document_xml: &[u8]) -> HotspotResult<Vec<u8>> {
    let cursor = io::Cursor::new(Vec::new());
    let mut zip = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    zip.start_file("[Content_Types].xml", options)
        .map_err(hotspot_error)?;
    zip.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
    )
    .map_err(hotspot_error)?;
    zip.start_file("_rels/.rels", options)
        .map_err(hotspot_error)?;
    zip.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
    )
    .map_err(hotspot_error)?;
    zip.start_file("word/document.xml", options)
        .map_err(hotspot_error)?;
    zip.write_all(document_xml).map_err(hotspot_error)?;
    zip.finish()
        .map(|cursor| cursor.into_inner())
        .map_err(hotspot_error)
}

fn build_shared_resource_pdf(page_count: u32) -> HotspotResult<Vec<u8>> {
    let page_object_start = 4_u32;
    let content_object_start = page_object_start
        .checked_add(page_count)
        .ok_or_else(|| HotspotError("shared PDF object overflow".to_owned()))?;
    let mut kids = String::new();
    for page in 0..page_count {
        kids.push_str(&format!("{} 0 R ", page_object_start + page));
    }
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {page_count} >>").into_bytes(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];
    for page in 0..page_count {
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
                content_object_start + page
            )
            .into_bytes(),
        );
    }
    for page in 0..page_count {
        let content = format!("BT /F1 10 Tf 10 80 Td (P{page:04}) Tj ET");
        objects.push(stream_object(content.as_bytes()));
    }
    assemble_pdf(objects)
}

fn build_vector_pdf() -> HotspotResult<Vec<u8>> {
    let mut content = String::from("q 10 10 180 180 re W n 20 20 160 160 re W* n ");
    for index in 0..128_u32 {
        let offset = coordinate(index % 16)? * 8.0;
        content.push_str(&format!(
            "{} {} m {} {} {} {} {} {} c B Q q 10 10 180 180 re W n ",
            20.0 + offset,
            20.0 + offset,
            40.0 + offset,
            5.0 + offset,
            80.0 + offset,
            60.0 + offset,
            120.0 + offset,
            30.0 + offset
        ));
    }
    for index in 0..256_u32 {
        let x = 20.0 + coordinate(index % 32)? * 5.0;
        let y = 20.0 + coordinate(index / 32)? * 20.0;
        content.push_str(&format!("{x} {y} 3 14 re f "));
    }
    content.push('Q');
    assemble_pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 220 220] /Resources << >> /Contents 4 0 R >>"
            .to_vec(),
        stream_object(content.as_bytes()),
    ])
}

fn stream_object(content: &[u8]) -> Vec<u8> {
    let mut object = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    object.extend_from_slice(content);
    object.extend_from_slice(b"\nendstream");
    object
}

fn assemble_pdf(objects: Vec<Vec<u8>>) -> HotspotResult<Vec<u8>> {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        let number = u32::try_from(index + 1)
            .map_err(|_| HotspotError("PDF object number overflow".to_owned()))?;
        pdf.extend_from_slice(format!("{number} 0 obj\n").as_bytes());
        pdf.extend_from_slice(object);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    let size = u32::try_from(objects.len() + 1)
        .map_err(|_| HotspotError("PDF object count overflow".to_owned()))?;
    pdf.extend_from_slice(format!("xref\n0 {size}\n").as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
    );
    Ok(pdf)
}

fn workspace_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("validation")
        .join(name)
}

fn bounded_json(value: &impl Serialize) -> HotspotResult<Vec<u8>> {
    let bytes = serde_json::to_vec(value).map_err(hotspot_error)?;
    if bytes.len() > MAX_RESULT_BYTES {
        return Err(HotspotError(format!(
            "hotspot result exceeded {} bytes",
            MAX_RESULT_BYTES
        )));
    }
    Ok(bytes)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn duration_ms(duration: std::time::Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

fn median(sorted: &[f64]) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let middle = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        (sorted[middle - 1] + sorted[middle]) / 2.0
    } else {
        sorted[middle]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_registry_is_exact_sorted_and_unique() {
        let names = CASES.iter().map(|case| case.name).collect::<Vec<_>>();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(names, sorted);
        assert_eq!(names.len(), 16);
    }

    #[test]
    fn hotspot_options_accept_only_bounded_output_and_iterations() {
        assert_eq!(
            parse_options(Vec::new()).map_err(|error| error.to_string()),
            Ok(Options {
                iterations: DEFAULT_ITERATIONS,
                output: None
            })
        );
        assert!(parse_options(vec!["--iterations".to_owned(), "0".to_owned()]).is_err());
        assert!(parse_options(vec!["--unknown".to_owned()]).is_err());
        assert!(parse_options(vec!["--output".to_owned()]).is_err());
    }

    #[test]
    fn generated_benchmark_inputs_are_structurally_valid() -> Result<(), Box<dyn std::error::Error>>
    {
        let document = paged_document(3)?;
        validate_canonical(&document)?;
        let source = DocumentSource::from_bytes(build_keep_next_docx(16)?)?;
        let parsed = parse_docx(&source)?;
        let laid_out = layout_docx(parsed)?;
        assert_eq!(laid_out.document.blocks.len(), 17);
        let (spans, rulings) = ruled_table_input(100)?;
        assert_eq!(rulings.len(), 100);
        assert_eq!(
            detect_tables(1, &spans, &rulings, RULING_PAGE_WIDTH, RULING_PAGE_HEIGHT)?.len(),
            1
        );
        let unique_rulings: std::collections::BTreeSet<_> = rulings
            .iter()
            .map(|r| {
                (
                    r.x0.to_bits(),
                    r.y0.to_bits(),
                    r.x1.to_bits(),
                    r.y1.to_bits(),
                )
            })
            .collect();
        assert_eq!(unique_rulings.len(), rulings.len());
        let unruled = unruled_table_input(100)?;
        assert_eq!(unruled.len(), 100);
        Ok(())
    }

    #[test]
    fn added_hotspot_cases_produce_expected_evidence() -> Result<(), Box<dyn std::error::Error>> {
        let mut visual = prepare_diff_visual_dirty_rects()?;
        let visual_measurement = visual.measure()?;
        let visual_value: serde_json::Value = serde_json::from_slice(&visual_measurement.result)?;
        assert!(visual_value["layout_changed_pages"].as_u64().unwrap_or(0) > 0);

        let mut hostile = prepare_hostile_defense_suite()?;
        let hostile_measurement = hostile.measure()?;
        let hostile_value: serde_json::Value = serde_json::from_slice(&hostile_measurement.result)?;
        assert_eq!(hostile_value["traversal_rejected"].as_bool(), Some(true));
        assert_eq!(
            hostile_value["malformed_pdf_rejected"].as_bool(),
            Some(true)
        );
        assert_eq!(hostile_value["deep_dql_rejected"].as_bool(), Some(true));
        assert_eq!(
            hostile_value["invalid_regex_rejected"].as_bool(),
            Some(true)
        );

        let mut resolved = prepare_resolve_ranked_multipage()?;
        let resolve_measurement = resolved.measure()?;
        let resolve_value: serde_json::Value = serde_json::from_slice(&resolve_measurement.result)?;
        assert!(
            resolve_value["candidates"]
                .as_array()
                .is_some_and(|items| items.len() >= 2)
        );

        let mut dql = prepare_spatial_dql_multipage()?;
        let dql_measurement = dql.measure()?;
        let dql_value: serde_json::Value = serde_json::from_slice(&dql_measurement.result)?;
        assert!(dql_value["total_matches"].as_u64().unwrap_or(0) > 0);
        Ok(())
    }

    #[test]
    fn full_ruled_table_input_has_ten_thousand_distinct_segments()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_, rulings) = ruled_table_input(TABLE_RULING_SCALE)?;
        let unique: std::collections::BTreeSet<_> = rulings
            .iter()
            .map(|r| {
                (
                    r.x0.to_bits(),
                    r.y0.to_bits(),
                    r.x1.to_bits(),
                    r.y1.to_bits(),
                )
            })
            .collect();
        assert_eq!(unique.len(), TABLE_RULING_SCALE);
        Ok(())
    }

    #[test]
    fn semantic_diff_benchmark_produces_non_empty_lineage() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut workload = prepare_semantic_diff()?;
        let measurement = workload.measure()?;
        let value: serde_json::Value = serde_json::from_slice(&measurement.result)?;
        assert!(
            value["lineage"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        );
        assert!(value["lineage_ambiguous"].as_u64().unwrap_or(0) > 0);
        assert!(value["lineage"].as_array().is_some_and(|items| {
            items.iter().any(|record| {
                record["candidates"]
                    .as_array()
                    .is_some_and(|candidates| candidates.len() >= 2)
            })
        }));
        assert!(value["paragraphs"]["moved"].as_u64().unwrap_or(0) > 0);
        assert!(value["paragraphs"]["modified"].as_u64().unwrap_or(0) > 0);
        assert!(value["tables"]["modified"].as_u64().unwrap_or(0) > 0);
        assert!(value["tables"]["moved"].as_u64().unwrap_or(0) > 0);
        Ok(())
    }
}
