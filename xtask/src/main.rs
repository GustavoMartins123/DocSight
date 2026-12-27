mod alloc_stats;
mod hotspots;

use docsight_core::{
    Document, DocumentFormat, DocumentSource, PressureProbe, SystemMemorySnapshot,
};
use docsight_layout::layout_docx;
use docsight_ooxml::parse_docx;
use docsight_pdf::PdfDocument;
use docsight_render::{
    DEFAULT_BAND_HEIGHT, PreparedDocument, RenderRequest, RenderTarget, render_prepared_bands,
    render_prepared_to_writer,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::Write as FmtWrite;
use std::io::{self, Write as IoWrite};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use xtask::tooling::memory::{
    OsPressureProbe, read_self_peak_memory, supports_peak_memory, wait_with_output_and_peak_memory,
};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

type TaskResult<T> = Result<T, Box<dyn Error>>;

const REPORT_SCHEMA: &str = "docsight.performance-report/v1";
const BUDGET_SCHEMA: &str = "docsight.performance-budgets/v1";
const RSS_LARGE_REPORT_SCHEMA: &str = "docsight.rss-large-report/v1";
const RSS_LARGE_DEFAULT_BUDGET_BYTES: u64 = 256 * 1024 * 1024;
const RSS_LARGE_PDF_PAGES: usize = 500;
const RSS_LARGE_CANVAS_PT: u32 = 10_000;
const RSS_LARGE_EXPECTED_RGB_BYTES: u64 = 10_000_u64 * 10_000_u64 * 3_u64;
const DEFAULT_ITERATIONS: u32 = 3;

struct CountingWriter(u64);

impl IoWrite for CountingWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let len =
            u64::try_from(buffer.len()).map_err(|_| io::Error::other("write length overflow"))?;
        self.0 = self
            .0
            .checked_add(len)
            .ok_or_else(|| io::Error::other("counted byte total overflow"))?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum FixtureKind {
    SampleDocx,
    SampleTablesDocx,
    SampleRenderPdf,
    SyntheticTablePdf,
    UnsupportedBin,
    ReportDocx,
    GeneratedDocx { blocks: usize },
    GeneratedPdf { pages: usize },
    LargeImagePdf { width: u32, height: u32 },
}

#[derive(Clone, Copy)]
struct ScenarioDefinition {
    name: &'static str,
    document_class: &'static str,
    workload: &'static str,
    fixture: FixtureKind,
}

const SCENARIOS: &[ScenarioDefinition] = &[
    ScenarioDefinition {
        name: "docx_small",
        document_class: "small",
        workload: "parse_layout_render",
        fixture: FixtureKind::SampleDocx,
    },
    ScenarioDefinition {
        name: "docx_medium",
        document_class: "medium",
        workload: "parse_layout_render",
        fixture: FixtureKind::ReportDocx,
    },
    ScenarioDefinition {
        name: "docx_5000_blocks",
        document_class: "large",
        workload: "parse_layout_render",
        fixture: FixtureKind::GeneratedDocx { blocks: 5_000 },
    },
    ScenarioDefinition {
        name: "pdf_1_page",
        document_class: "small",
        workload: "parse_normalize_render",
        fixture: FixtureKind::GeneratedPdf { pages: 1 },
    },
    ScenarioDefinition {
        name: "pdf_100_pages",
        document_class: "medium",
        workload: "parse_normalize_render",
        fixture: FixtureKind::GeneratedPdf { pages: 100 },
    },
    ScenarioDefinition {
        name: "pdf_1000_pages",
        document_class: "large",
        workload: "parse_normalize_render",
        fixture: FixtureKind::GeneratedPdf { pages: 1_000 },
    },
    ScenarioDefinition {
        name: "pdf_large_image",
        document_class: "large_image",
        workload: "parse_normalize_render",
        fixture: FixtureKind::LargeImagePdf {
            width: 2_048,
            height: 2_048,
        },
    },
];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PerformanceBudgets {
    schema: String,
    reference: ReferenceEnvironment,
    iterations: u32,
    scenarios: Vec<ScenarioBudget>,
    growth_limits: Vec<GrowthBudget>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReferenceEnvironment {
    os: String,
    architecture: String,
    profile: String,
    rust: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScenarioBudget {
    name: String,
    minimum_pages: u64,
    minimum_objects: u64,
    maximum_parse_time_ms: u64,
    maximum_layout_or_normalize_time_ms: u64,
    maximum_render_time_ms: u64,
    maximum_wall_time_ms: u64,
    maximum_peak_memory_bytes: u64,
    maximum_output_size_bytes: u64,
    minimum_objects_per_second: f64,
    minimum_pages_per_second: f64,
    #[serde(default)]
    maximum_alloc_count: Option<u64>,
    #[serde(default)]
    maximum_total_allocated_bytes: Option<u64>,
    #[serde(default)]
    maximum_peak_live_bytes: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrowthBudget {
    baseline: String,
    scaled: String,
    maximum_peak_memory_ratio: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkerMetrics {
    input_size_bytes: u64,
    parse_time_ns: u64,
    layout_time_ns: Option<u64>,
    normalize_time_ns: Option<u64>,
    render_time_ns: u64,
    output_size_bytes: u64,
    ir_size_bytes: u64,
    png_size_bytes: u64,
    pages: u64,
    objects: u64,
    peak_memory_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allocations: Option<alloc_stats::AllocSnapshot>,
}

#[derive(Clone, Debug, Serialize)]
struct ScenarioReport {
    name: String,
    document_class: String,
    workload: String,
    iterations: u32,
    input_size_bytes: u64,
    parse_time_ms: f64,
    layout_time_ms: Option<f64>,
    normalize_time_ms: Option<f64>,
    render_time_ms: f64,
    wall_time_ms: f64,
    peak_memory_bytes: u64,
    output_size_bytes: u64,
    ir_size_bytes: u64,
    png_size_bytes: u64,
    pages: u64,
    objects: u64,
    objects_per_second: f64,
    pages_per_second: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allocations: Option<alloc_stats::AllocSnapshot>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RssLargeWorkerMetrics {
    workload: String,
    pages: u64,
    width_px: Option<u32>,
    height_px: Option<u32>,
    output_bytes: u64,
    elapsed_ms: f64,
    peak_memory_bytes: u64,
    memory_before: Option<SystemMemorySnapshot>,
    memory_after: Option<SystemMemorySnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allocations: Option<alloc_stats::AllocSnapshot>,
}

#[derive(Clone, Debug, Serialize)]
struct RssLargeWorkloadReport {
    workload: String,
    pages: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    width_px: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    height_px: Option<u32>,
    output_bytes: u64,
    elapsed_ms: f64,
    peak_memory_bytes: u64,
    max_peak_memory_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_before: Option<SystemMemorySnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_after: Option<SystemMemorySnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allocations: Option<alloc_stats::AllocSnapshot>,
}

#[derive(Debug, Serialize)]
struct RssLargeReport {
    schema: &'static str,
    engine: &'static str,
    host: HostEnvironment,
    workloads: Vec<RssLargeWorkloadReport>,
}

#[derive(Debug, Serialize)]
struct HostEnvironment {
    os: &'static str,
    architecture: &'static str,
    profile: &'static str,
}

#[derive(Debug, Serialize)]
struct PerformanceReport {
    schema: &'static str,
    engine: &'static str,
    host: HostEnvironment,
    scenarios: Vec<ScenarioReport>,
}

struct WorkerSample {
    metrics: WorkerMetrics,
    wall_time_ns: u64,
    peak_memory_bytes: u64,
}

struct PreparedFixtures {
    _directory: TempDir,
    paths: BTreeMap<&'static str, PathBuf>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(1)
        }
    }
}

fn run() -> TaskResult<()> {
    let mut arguments = std::env::args().skip(1);
    match arguments.next().as_deref() {
        Some("benchmark") => {
            let rest: Vec<String> = arguments.collect();
            if rest.first().is_some_and(|command| command == "operations") {
                run_operation_command(rest[1..].to_vec())
            } else if rest.first().is_some_and(|command| command == "hotspots") {
                hotspots::run(rest[1..].to_vec())
            } else if rest.first().is_some_and(|command| command == "rss-large") {
                run_rss_large_command(rest[1..].to_vec())
            } else {
                run_benchmark_command(rest)
            }
        }
        Some("__benchmark-worker") => {
            let path = arguments
                .next()
                .ok_or_else(|| failure("benchmark worker requires a document path"))?;
            if arguments.next().is_some() {
                return Err(failure("benchmark worker received unexpected arguments"));
            }
            alloc_stats::reset();
            let mut metrics = measure_document(Path::new(&path))?;
            metrics.allocations = alloc_stats::snapshot();
            metrics.peak_memory_bytes = read_self_peak_memory()?;
            serde_json::to_writer(io::stdout().lock(), &metrics)?;
            Ok(())
        }
        Some("__rss-large-worker") => {
            let workload = arguments
                .next()
                .ok_or_else(|| failure("rss-large worker requires a workload name"))?;
            if arguments.next().is_some() {
                return Err(failure("rss-large worker received unexpected arguments"));
            }
            let metrics = measure_rss_large_workload(&workload)?;
            serde_json::to_writer(io::stdout().lock(), &metrics)?;
            Ok(())
        }
        Some(command) => Err(failure(format!("unknown xtask command: {command}"))),
        None => Err(failure(
            "usage: cargo run --locked --release -p xtask --bin xtask -- benchmark [--check] [--budgets PATH] [--output PATH] | benchmark operations [--check] [--iterations N] [--output PATH] | benchmark hotspots [--iterations N] [--output PATH] | benchmark rss-large [--check] [--output PATH]",
        )),
    }
}

fn run_benchmark_command(arguments: Vec<String>) -> TaskResult<()> {
    let mut check = false;
    let mut budgets_path = PathBuf::from("benchmarks/ds9-budgets.json");
    let mut output_path = None;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--check" => check = true,
            "--budgets" => {
                index += 1;
                budgets_path = PathBuf::from(
                    arguments
                        .get(index)
                        .ok_or_else(|| failure("--budgets requires a path"))?,
                );
            }
            "--output" => {
                index += 1;
                output_path = Some(PathBuf::from(
                    arguments
                        .get(index)
                        .ok_or_else(|| failure("--output requires a path"))?,
                ));
            }
            argument => return Err(failure(format!("unknown benchmark argument: {argument}"))),
        }
        index += 1;
    }
    ensure_supported_host()?;
    let budgets = read_budgets(&budgets_path)?;
    validate_budgets(&budgets)?;
    let iterations = if check {
        budgets.iterations
    } else {
        DEFAULT_ITERATIONS
    };
    let fixtures = prepare_fixtures()?;
    let executable = std::env::current_exe()?;
    let mut reports = Vec::with_capacity(SCENARIOS.len());
    for definition in SCENARIOS {
        let path = fixtures
            .paths
            .get(definition.name)
            .ok_or_else(|| failure(format!("fixture was not prepared: {}", definition.name)))?;
        reports.push(measure_scenario(&executable, definition, path, iterations)?);
    }
    let report = PerformanceReport {
        schema: REPORT_SCHEMA,
        engine: env!("CARGO_PKG_VERSION"),
        host: HostEnvironment {
            os: std::env::consts::OS,
            architecture: std::env::consts::ARCH,
            profile: "release",
        },
        scenarios: reports,
    };
    let encoded = serde_json::to_vec_pretty(&report)?;
    if let Some(path) = output_path {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, &encoded)?;
    }
    io::stdout().lock().write_all(&encoded)?;
    io::stdout().lock().write_all(b"\n")?;
    if check {
        let violations = budget_violations(&report, &budgets)?;
        if !violations.is_empty() {
            return Err(failure(format!(
                "performance budget violations:\n{}",
                violations.join("\n")
            )));
        }
    }
    Ok(())
}

fn ensure_supported_host() -> TaskResult<()> {
    if supports_peak_memory() {
        Ok(())
    } else {
        Err(failure(
            "peak-memory measurement requires Windows, Linux, or macOS",
        ))
    }
}

fn read_budgets(path: &Path) -> TaskResult<PerformanceBudgets> {
    let bytes = std::fs::read(path)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn validate_budgets(budgets: &PerformanceBudgets) -> TaskResult<()> {
    if budgets.schema != BUDGET_SCHEMA {
        return Err(failure(format!(
            "unexpected performance budget schema: {}",
            budgets.schema
        )));
    }
    if budgets.reference.os != "linux"
        || budgets.reference.architecture != "x86_64"
        || budgets.reference.profile != "release"
        || budgets.reference.rust != "1.96.0"
    {
        return Err(failure(
            "performance budgets must target Linux x86_64, release, Rust 1.96.0",
        ));
    }
    if budgets.iterations == 0 {
        return Err(failure("performance budget iterations must be positive"));
    }
    let expected = SCENARIOS
        .iter()
        .map(|scenario| scenario.name)
        .collect::<BTreeSet<_>>();
    let actual = budgets
        .scenarios
        .iter()
        .map(|scenario| scenario.name.as_str())
        .collect::<BTreeSet<_>>();
    if expected != actual || actual.len() != budgets.scenarios.len() {
        return Err(failure(
            "performance budgets must contain every scenario exactly once",
        ));
    }
    for scenario in &budgets.scenarios {
        for (label, value) in [
            ("maximum_alloc_count", scenario.maximum_alloc_count),
            (
                "maximum_total_allocated_bytes",
                scenario.maximum_total_allocated_bytes,
            ),
            ("maximum_peak_live_bytes", scenario.maximum_peak_live_bytes),
        ] {
            if value == Some(0) {
                return Err(failure(format!(
                    "{}.{label} must be positive when configured",
                    scenario.name
                )));
            }
        }
    }
    for growth in &budgets.growth_limits {
        if !actual.contains(growth.baseline.as_str()) || !actual.contains(growth.scaled.as_str()) {
            return Err(failure(format!(
                "growth limit references an unknown scenario: {} -> {}",
                growth.baseline, growth.scaled
            )));
        }
        if !growth.maximum_peak_memory_ratio.is_finite() || growth.maximum_peak_memory_ratio <= 0.0
        {
            return Err(failure("peak-memory growth ratios must be positive"));
        }
    }
    Ok(())
}

fn prepare_fixtures() -> TaskResult<PreparedFixtures> {
    let directory = tempfile::tempdir()?;
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| failure("xtask has no workspace parent"))?
        .to_path_buf();
    let mut paths = BTreeMap::new();
    for scenario in SCENARIOS {
        let path = match scenario.fixture {
            FixtureKind::SampleDocx => root.join("fixtures/validation/sample_headings.docx"),
            FixtureKind::SampleTablesDocx => root.join("fixtures/validation/sample_tables.docx"),
            FixtureKind::SampleRenderPdf => root.join("fixtures/validation/sample_render.pdf"),
            FixtureKind::SyntheticTablePdf => root.join("fixtures/validation/synthetic_table.pdf"),
            FixtureKind::UnsupportedBin => root.join("fixtures/validation/unsupported.bin"),
            FixtureKind::ReportDocx => root.join("fixtures/validation/sample_report.docx"),
            FixtureKind::GeneratedDocx { blocks } => {
                let path = directory.path().join(format!("{blocks}-blocks.docx"));
                std::fs::write(&path, build_docx(blocks)?)?;
                path
            }
            FixtureKind::GeneratedPdf { pages } => {
                let path = directory.path().join(format!("{pages}-pages.pdf"));
                std::fs::write(&path, build_multipage_pdf(pages)?)?;
                path
            }
            FixtureKind::LargeImagePdf { width, height } => {
                let path = directory.path().join(format!("{width}x{height}-image.pdf"));
                std::fs::write(&path, build_large_image_pdf(width, height)?)?;
                path
            }
        };
        if !path.is_file() {
            return Err(failure(format!(
                "performance fixture does not exist: {}",
                path.display()
            )));
        }
        paths.insert(scenario.name, path);
    }
    Ok(PreparedFixtures {
        _directory: directory,
        paths,
    })
}

fn measure_scenario(
    executable: &Path,
    definition: &ScenarioDefinition,
    path: &Path,
    iterations: u32,
) -> TaskResult<ScenarioReport> {
    let mut samples = Vec::with_capacity(usize::try_from(iterations)?);
    for _ in 0..iterations {
        samples.push(run_worker(executable, path)?);
    }
    let first = samples
        .first()
        .ok_or_else(|| failure("benchmark scenario produced no samples"))?;
    for sample in &samples[1..] {
        if sample.metrics.input_size_bytes != first.metrics.input_size_bytes
            || sample.metrics.output_size_bytes != first.metrics.output_size_bytes
            || sample.metrics.ir_size_bytes != first.metrics.ir_size_bytes
            || sample.metrics.png_size_bytes != first.metrics.png_size_bytes
            || sample.metrics.pages != first.metrics.pages
            || sample.metrics.objects != first.metrics.objects
            || sample.metrics.layout_time_ns.is_some() != first.metrics.layout_time_ns.is_some()
            || sample.metrics.normalize_time_ns.is_some()
                != first.metrics.normalize_time_ns.is_some()
            || sample.metrics.allocations.is_some() != first.metrics.allocations.is_some()
        {
            return Err(failure(format!(
                "benchmark scenario produced inconsistent results: {}",
                definition.name
            )));
        }
    }
    let allocations =
        aggregate_allocations(samples.iter().map(|sample| sample.metrics.allocations));
    if alloc_stats::is_enabled() && allocations.is_none() {
        return Err(failure(format!(
            "allocation telemetry was not produced for {}",
            definition.name
        )));
    }
    let parse_time_ns = median(samples.iter().map(|sample| sample.metrics.parse_time_ns))?;
    let layout_time_ns =
        median_optional(samples.iter().map(|sample| sample.metrics.layout_time_ns))?;
    let normalize_time_ns = median_optional(
        samples
            .iter()
            .map(|sample| sample.metrics.normalize_time_ns),
    )?;
    let render_time_ns = median(samples.iter().map(|sample| sample.metrics.render_time_ns))?;
    let processing_time_ns = parse_time_ns
        .saturating_add(layout_time_ns.unwrap_or_default())
        .saturating_add(normalize_time_ns.unwrap_or_default());
    let wall_time_ns = median(samples.iter().map(|sample| sample.wall_time_ns))?;
    let peak_memory_bytes = samples
        .iter()
        .map(|sample| sample.peak_memory_bytes)
        .max()
        .ok_or_else(|| failure("benchmark scenario has no memory sample"))?;
    Ok(ScenarioReport {
        name: definition.name.to_owned(),
        document_class: definition.document_class.to_owned(),
        workload: definition.workload.to_owned(),
        iterations,
        input_size_bytes: first.metrics.input_size_bytes,
        parse_time_ms: milliseconds(parse_time_ns),
        layout_time_ms: layout_time_ns.map(milliseconds),
        normalize_time_ms: normalize_time_ns.map(milliseconds),
        render_time_ms: milliseconds(render_time_ns),
        wall_time_ms: milliseconds(wall_time_ns),
        peak_memory_bytes,
        output_size_bytes: first.metrics.output_size_bytes,
        ir_size_bytes: first.metrics.ir_size_bytes,
        png_size_bytes: first.metrics.png_size_bytes,
        pages: first.metrics.pages,
        objects: first.metrics.objects,
        objects_per_second: rate(first.metrics.objects, processing_time_ns),
        pages_per_second: rate(first.metrics.pages, processing_time_ns),
        allocations,
    })
}

fn aggregate_allocations(
    snapshots: impl Iterator<Item = Option<alloc_stats::AllocSnapshot>>,
) -> Option<alloc_stats::AllocSnapshot> {
    let mut combined: Option<alloc_stats::AllocSnapshot> = None;
    for snapshot in snapshots {
        let item = snapshot?;
        combined = Some(match combined {
            None => item,
            Some(current) => alloc_stats::AllocSnapshot {
                alloc_count: current.alloc_count.max(item.alloc_count),
                realloc_count: current.realloc_count.max(item.realloc_count),
                dealloc_count: current.dealloc_count.max(item.dealloc_count),
                total_allocated_bytes: current
                    .total_allocated_bytes
                    .max(item.total_allocated_bytes),
                live_bytes: current.live_bytes.max(item.live_bytes),
                peak_live_bytes: current.peak_live_bytes.max(item.peak_live_bytes),
            },
        });
    }
    combined
}

fn run_worker(executable: &Path, path: &Path) -> TaskResult<WorkerSample> {
    let started = Instant::now();
    let child = Command::new(executable)
        .arg("__benchmark-worker")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (output, observed_peak_memory_bytes) = wait_with_output_and_peak_memory(child)?;
    let wall_time_ns = duration_ns(started.elapsed())?;
    if !output.status.success() {
        return Err(failure(format!(
            "benchmark worker failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let metrics: WorkerMetrics = serde_json::from_slice(&output.stdout)?;
    let peak_memory_bytes = observed_peak_memory_bytes.max(metrics.peak_memory_bytes);
    if peak_memory_bytes == 0 {
        return Err(failure(format!(
            "peak memory could not be measured for {}",
            path.display()
        )));
    }
    Ok(WorkerSample {
        metrics,
        wall_time_ns,
        peak_memory_bytes,
    })
}

fn run_rss_large_command(arguments: Vec<String>) -> TaskResult<()> {
    let mut check = false;
    let mut output_path = None;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--check" => check = true,
            "--output" => {
                index += 1;
                output_path = Some(PathBuf::from(
                    arguments
                        .get(index)
                        .ok_or_else(|| failure("--output requires a path"))?,
                ));
            }
            argument => {
                return Err(failure(format!("unknown rss-large argument: {argument}")));
            }
        }
        index += 1;
    }
    ensure_supported_host()?;
    let executable = std::env::current_exe()?;
    let mut workloads = Vec::with_capacity(2);
    for workload in ["pdf_500_pages", "raster_banded_100mp"] {
        let child = Command::new(&executable)
            .arg("__rss-large-worker")
            .arg(workload)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (output, observed_peak_memory_bytes) = wait_with_output_and_peak_memory(child)?;
        if !output.status.success() {
            return Err(failure(format!(
                "rss-large worker failed for {workload}: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        let metrics: RssLargeWorkerMetrics = serde_json::from_slice(&output.stdout)?;
        if alloc_stats::is_enabled() && metrics.allocations.is_none() {
            return Err(failure(format!(
                "allocation telemetry was not produced for {workload}"
            )));
        }
        let peak_memory_bytes = observed_peak_memory_bytes.max(metrics.peak_memory_bytes);
        if peak_memory_bytes == 0 {
            return Err(failure(format!(
                "peak memory could not be measured for {workload}"
            )));
        }
        workloads.push(RssLargeWorkloadReport {
            workload: metrics.workload,
            pages: metrics.pages,
            width_px: metrics.width_px,
            height_px: metrics.height_px,
            output_bytes: metrics.output_bytes,
            elapsed_ms: metrics.elapsed_ms,
            peak_memory_bytes,
            max_peak_memory_bytes: RSS_LARGE_DEFAULT_BUDGET_BYTES,
            memory_before: metrics.memory_before,
            memory_after: metrics.memory_after,
            allocations: metrics.allocations,
        });
    }
    let report = RssLargeReport {
        schema: RSS_LARGE_REPORT_SCHEMA,
        engine: env!("CARGO_PKG_VERSION"),
        host: HostEnvironment {
            os: std::env::consts::OS,
            architecture: std::env::consts::ARCH,
            profile: "release",
        },
        workloads,
    };
    let encoded = serde_json::to_vec_pretty(&report)?;
    if let Some(path) = output_path {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, &encoded)?;
    }
    io::stdout().lock().write_all(&encoded)?;
    io::stdout().lock().write_all(b"\n")?;
    if check {
        let mut violations = Vec::new();
        for item in &report.workloads {
            check_maximum(
                &mut violations,
                &item.workload,
                "peak_memory_bytes",
                item.peak_memory_bytes as f64,
                item.max_peak_memory_bytes as f64,
            );
        }
        if !violations.is_empty() {
            return Err(failure(format!(
                "rss-large budget violations:\n{}",
                violations.join("\n")
            )));
        }
    }
    Ok(())
}

fn measure_rss_large_workload(workload: &str) -> TaskResult<RssLargeWorkerMetrics> {
    let probe = OsPressureProbe::new();
    let directory = tempfile::tempdir()?;
    match workload {
        "pdf_500_pages" => {
            let path = directory.path().join("pdf-500-pages.pdf");
            std::fs::write(&path, build_multipage_pdf(RSS_LARGE_PDF_PAGES)?)?;
            let memory_before = probe.memory_snapshot();
            alloc_stats::reset();
            let started = Instant::now();
            let source = DocumentSource::open(&path)?;
            let pdf = PdfDocument::open(&source)?;
            let document = pdf.to_document()?;
            let mut ir_counter = CountingWriter(0);
            serde_json::to_writer(&mut ir_counter, &document)?;
            let elapsed_ms = milliseconds(duration_ns(started.elapsed())?);
            let allocations = alloc_stats::snapshot();
            let memory_after = probe.memory_snapshot();
            let pages = u64::try_from(document.pages.len())?;
            if pages != u64::try_from(RSS_LARGE_PDF_PAGES)? {
                return Err(failure(format!(
                    "pdf_500_pages produced {pages} pages instead of {RSS_LARGE_PDF_PAGES}"
                )));
            }
            Ok(RssLargeWorkerMetrics {
                workload: workload.to_owned(),
                pages,
                width_px: None,
                height_px: None,
                output_bytes: ir_counter.0,
                elapsed_ms,
                peak_memory_bytes: read_self_peak_memory()?,
                memory_before,
                memory_after,
                allocations,
            })
        }
        "raster_banded_100mp" => {
            let path = directory.path().join("canvas-100mp.pdf");
            std::fs::write(
                &path,
                build_large_canvas_pdf(RSS_LARGE_CANVAS_PT, RSS_LARGE_CANVAS_PT)?,
            )?;
            let memory_before = probe.memory_snapshot();
            alloc_stats::reset();
            let started = Instant::now();
            let source = DocumentSource::open(&path)?;
            let prepared = PreparedDocument::open(&source, None)?;
            let mut rgb_counter = CountingWriter(0);
            let (metadata, _) = render_prepared_bands(
                &prepared,
                &RenderRequest {
                    target: RenderTarget::Page { page: 1 },
                    dpi: 72,
                },
                DEFAULT_BAND_HEIGHT,
                |_y0, _active_h, band| {
                    rgb_counter
                        .write_all(band)
                        .map_err(|source| docsight_core::DocsightError::Io {
                            path: path.clone(),
                            source,
                        })
                },
            )?;
            let elapsed_ms = milliseconds(duration_ns(started.elapsed())?);
            let allocations = alloc_stats::snapshot();
            let memory_after = probe.memory_snapshot();
            if metadata.width_px != RSS_LARGE_CANVAS_PT
                || metadata.height_px != RSS_LARGE_CANVAS_PT
                || rgb_counter.0 != RSS_LARGE_EXPECTED_RGB_BYTES
            {
                return Err(failure(format!(
                    "raster_banded_100mp produced {}x{} ({} bytes) instead of {RSS_LARGE_CANVAS_PT}x{RSS_LARGE_CANVAS_PT} ({RSS_LARGE_EXPECTED_RGB_BYTES} bytes)",
                    metadata.width_px, metadata.height_px, rgb_counter.0
                )));
            }
            Ok(RssLargeWorkerMetrics {
                workload: workload.to_owned(),
                pages: 1,
                width_px: Some(metadata.width_px),
                height_px: Some(metadata.height_px),
                output_bytes: rgb_counter.0,
                elapsed_ms,
                peak_memory_bytes: read_self_peak_memory()?,
                memory_before,
                memory_after,
                allocations,
            })
        }
        other => Err(failure(format!("unknown rss-large workload: {other}"))),
    }
}

fn measure_document(path: &Path) -> TaskResult<WorkerMetrics> {
    let source = DocumentSource::open(path)?;
    match source.format() {
        DocumentFormat::Docx => measure_docx(&source),
        DocumentFormat::Pdf => measure_pdf(&source),
    }
}

fn measure_docx(source: &DocumentSource) -> TaskResult<WorkerMetrics> {
    let parse_started = Instant::now();
    let parsed = parse_docx(source)?;
    let parse_time_ns = duration_ns(parse_started.elapsed())?;
    let layout_started = Instant::now();
    let laid_out = layout_docx(parsed)?;
    let layout_time_ns = duration_ns(layout_started.elapsed())?;
    finish_measurement(
        source,
        (*laid_out.document).clone(),
        parse_time_ns,
        Some(layout_time_ns),
        None,
    )
}

fn measure_pdf(source: &DocumentSource) -> TaskResult<WorkerMetrics> {
    let parse_started = Instant::now();
    let pdf = PdfDocument::open(source)?;
    let parse_time_ns = duration_ns(parse_started.elapsed())?;
    let normalize_started = Instant::now();
    let document = pdf.to_document()?;
    let normalize_time_ns = duration_ns(normalize_started.elapsed())?;
    finish_measurement(
        source,
        document,
        parse_time_ns,
        None,
        Some(normalize_time_ns),
    )
}

fn finish_measurement(
    source: &DocumentSource,
    document: Document,
    parse_time_ns: u64,
    layout_time_ns: Option<u64>,
    normalize_time_ns: Option<u64>,
) -> TaskResult<WorkerMetrics> {
    let render_started = Instant::now();
    let prepared = PreparedDocument::open(source, None)?;
    let (_, _, png_counter) = render_prepared_to_writer(
        &prepared,
        &RenderRequest {
            target: RenderTarget::Page { page: 1 },
            dpi: 72,
        },
        CountingWriter(0),
    )?;
    let render_time_ns = duration_ns(render_started.elapsed())?;
    let mut ir_counter = CountingWriter(0);
    serde_json::to_writer(&mut ir_counter, &document)?;
    let ir_size_bytes = ir_counter.0;
    let png_size_bytes = png_counter.0;
    let output_size_bytes = ir_size_bytes
        .checked_add(png_size_bytes)
        .ok_or_else(|| failure("benchmark output byte count overflow"))?;
    Ok(WorkerMetrics {
        input_size_bytes: source.size_bytes(),
        parse_time_ns,
        layout_time_ns,
        normalize_time_ns,
        render_time_ns,
        output_size_bytes,
        ir_size_bytes,
        png_size_bytes,
        pages: u64::try_from(document.pages.len())?,
        objects: u64::try_from(document.object_ids()?.len())?,
        peak_memory_bytes: 0,
        allocations: None,
    })
}

fn budget_violations(
    report: &PerformanceReport,
    budgets: &PerformanceBudgets,
) -> TaskResult<Vec<String>> {
    let reports = report
        .scenarios
        .iter()
        .map(|scenario| (scenario.name.as_str(), scenario))
        .collect::<BTreeMap<_, _>>();
    let mut violations = Vec::new();
    for budget in &budgets.scenarios {
        let scenario = reports
            .get(budget.name.as_str())
            .ok_or_else(|| failure(format!("missing benchmark report: {}", budget.name)))?;
        check_minimum(
            &mut violations,
            &budget.name,
            "pages",
            scenario.pages as f64,
            budget.minimum_pages as f64,
        );
        check_minimum(
            &mut violations,
            &budget.name,
            "objects",
            scenario.objects as f64,
            budget.minimum_objects as f64,
        );
        check_maximum(
            &mut violations,
            &budget.name,
            "parse_time_ms",
            scenario.parse_time_ms,
            budget.maximum_parse_time_ms as f64,
        );
        let layout_or_normalize = scenario
            .layout_time_ms
            .or(scenario.normalize_time_ms)
            .ok_or_else(|| failure(format!("missing layout or normalize time: {}", budget.name)))?;
        check_maximum(
            &mut violations,
            &budget.name,
            "layout_or_normalize_time_ms",
            layout_or_normalize,
            budget.maximum_layout_or_normalize_time_ms as f64,
        );
        check_maximum(
            &mut violations,
            &budget.name,
            "render_time_ms",
            scenario.render_time_ms,
            budget.maximum_render_time_ms as f64,
        );
        check_maximum(
            &mut violations,
            &budget.name,
            "wall_time_ms",
            scenario.wall_time_ms,
            budget.maximum_wall_time_ms as f64,
        );
        check_maximum(
            &mut violations,
            &budget.name,
            "peak_memory_bytes",
            scenario.peak_memory_bytes as f64,
            budget.maximum_peak_memory_bytes as f64,
        );
        check_maximum(
            &mut violations,
            &budget.name,
            "output_size_bytes",
            scenario.output_size_bytes as f64,
            budget.maximum_output_size_bytes as f64,
        );
        check_minimum(
            &mut violations,
            &budget.name,
            "objects_per_second",
            scenario.objects_per_second,
            budget.minimum_objects_per_second,
        );
        check_minimum(
            &mut violations,
            &budget.name,
            "pages_per_second",
            scenario.pages_per_second,
            budget.minimum_pages_per_second,
        );
        if let Some(allocations) = scenario.allocations {
            if let Some(maximum) = budget.maximum_alloc_count {
                check_maximum(
                    &mut violations,
                    &budget.name,
                    "alloc_count",
                    allocations.alloc_count as f64,
                    maximum as f64,
                );
            }
            if let Some(maximum) = budget.maximum_total_allocated_bytes {
                check_maximum(
                    &mut violations,
                    &budget.name,
                    "total_allocated_bytes",
                    allocations.total_allocated_bytes as f64,
                    maximum as f64,
                );
            }
            if let Some(maximum) = budget.maximum_peak_live_bytes {
                check_maximum(
                    &mut violations,
                    &budget.name,
                    "peak_live_bytes",
                    allocations.peak_live_bytes as f64,
                    maximum as f64,
                );
            }
        }
    }
    for growth in &budgets.growth_limits {
        let baseline = reports
            .get(growth.baseline.as_str())
            .ok_or_else(|| failure(format!("missing baseline report: {}", growth.baseline)))?;
        let scaled = reports
            .get(growth.scaled.as_str())
            .ok_or_else(|| failure(format!("missing scaled report: {}", growth.scaled)))?;
        let ratio = scaled.peak_memory_bytes as f64 / baseline.peak_memory_bytes as f64;
        check_maximum(
            &mut violations,
            &growth.scaled,
            "peak_memory_growth_ratio",
            ratio,
            growth.maximum_peak_memory_ratio,
        );
    }
    Ok(violations)
}

fn check_minimum(
    violations: &mut Vec<String>,
    scenario: &str,
    metric: &str,
    actual: f64,
    minimum: f64,
) {
    if actual < minimum {
        violations.push(format!(
            "{scenario}.{metric} was {actual:.3}, minimum is {minimum:.3}"
        ));
    }
}

const OP_REPORT_SCHEMA: &str = "docsight.operation-report/v1";
const OP_BUDGET_SCHEMA: &str = "docsight.operation-budgets/v1";

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpExpectation {
    Success,
    TypedError { exit: i64, code: &'static str },
}

#[derive(Clone, Copy)]
struct OperationDefinition {
    name: &'static str,
    fixture: FixtureKind,
    reference: Option<FixtureKind>,
    cacheable: bool,
    artifact: bool,
    expectation: OpExpectation,
    template: &'static [&'static str],
}

const OPERATIONS: &[OperationDefinition] = &[
    OperationDefinition {
        name: "inspect_tables",
        fixture: FixtureKind::SampleTablesDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["inspect", "{DOC}", "--budget", "16kb"],
    },
    OperationDefinition {
        name: "text_tables",
        fixture: FixtureKind::SampleTablesDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["text", "{DOC}", "--max-items", "20", "--text-limit", "2000"],
    },
    OperationDefinition {
        name: "tables_list",
        fixture: FixtureKind::SampleTablesDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["tables", "{DOC}", "--budget", "8kb"],
    },
    OperationDefinition {
        name: "outline_headings",
        fixture: FixtureKind::SampleDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["outline", "{DOC}"],
    },
    OperationDefinition {
        name: "overview_headings",
        fixture: FixtureKind::SampleDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["overview", "{DOC}", "--max-items", "20"],
    },
    OperationDefinition {
        name: "coverage_tables",
        fixture: FixtureKind::SampleTablesDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["coverage", "{DOC}"],
    },
    OperationDefinition {
        name: "resolve_table",
        fixture: FixtureKind::SampleTablesDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &[
            "resolve", "{DOC}", "--text", "Col 1", "--kind", "table", "--budget", "4kb",
        ],
    },
    OperationDefinition {
        name: "context_table",
        fixture: FixtureKind::SampleTablesDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &[
            "context",
            "{DOC}",
            "tbl_6fde9f50d14887bd230e213c487c1941",
            "--include",
            "content",
        ],
    },
    OperationDefinition {
        name: "evidence_table",
        fixture: FixtureKind::SampleTablesDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["evidence", "{DOC}", "tbl_6fde9f50d14887bd230e213c487c1941"],
    },
    OperationDefinition {
        name: "peek_headings",
        fixture: FixtureKind::SampleDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["peek", "{DOC}", "--page", "1"],
    },
    OperationDefinition {
        name: "focus_headings",
        fixture: FixtureKind::SampleDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["focus", "{DOC}", "--pages", "1..1", "--max-items", "20"],
    },
    OperationDefinition {
        name: "page_tables",
        fixture: FixtureKind::SampleTablesDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["page", "{DOC}", "1"],
    },
    OperationDefinition {
        name: "hit_headings",
        fixture: FixtureKind::SampleDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["hit", "{DOC}", "--page", "1", "--point", "100,80"],
    },
    OperationDefinition {
        name: "fingerprint_tables",
        fixture: FixtureKind::SampleTablesDocx,
        reference: None,
        cacheable: false,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["fingerprint", "{DOC}"],
    },
    OperationDefinition {
        name: "inspect_pdf",
        fixture: FixtureKind::SyntheticTablePdf,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["inspect", "{DOC}", "--budget", "8kb"],
    },
    OperationDefinition {
        name: "text_pdf",
        fixture: FixtureKind::SyntheticTablePdf,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["text", "{DOC}", "--max-items", "10", "--text-limit", "1000"],
    },
    OperationDefinition {
        name: "find_pdf",
        fixture: FixtureKind::SyntheticTablePdf,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["find", "{DOC}", "EVENT"],
    },
    OperationDefinition {
        name: "tables_pdf",
        fixture: FixtureKind::SyntheticTablePdf,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["tables", "{DOC}", "--budget", "8kb"],
    },
    OperationDefinition {
        name: "evidence_pdf",
        fixture: FixtureKind::SyntheticTablePdf,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["evidence", "{DOC}", "cell_40ec85c90d3f0d6fac41ad1db44c74c0"],
    },
    OperationDefinition {
        name: "inspect_medium",
        fixture: FixtureKind::ReportDocx,
        reference: None,
        cacheable: true,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["inspect", "{DOC}", "--budget", "32kb"],
    },
    OperationDefinition {
        name: "diff_pair",
        fixture: FixtureKind::SampleDocx,
        reference: Some(FixtureKind::SampleTablesDocx),
        cacheable: false,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["diff", "{DOC}", "{REF}"],
    },
    OperationDefinition {
        name: "diff_self",
        fixture: FixtureKind::SampleTablesDocx,
        reference: None,
        cacheable: false,
        artifact: false,
        expectation: OpExpectation::Success,
        template: &["diff", "{DOC}", "{DOC}"],
    },
    OperationDefinition {
        name: "render_tables",
        fixture: FixtureKind::SampleTablesDocx,
        reference: None,
        cacheable: false,
        artifact: true,
        expectation: OpExpectation::Success,
        template: &[
            "render", "{DOC}", "--page", "1", "--dpi", "36", "--out", "{OUT}",
        ],
    },
    OperationDefinition {
        name: "render_pdf",
        fixture: FixtureKind::SampleRenderPdf,
        reference: None,
        cacheable: false,
        artifact: true,
        expectation: OpExpectation::Success,
        template: &[
            "render", "{DOC}", "--page", "1", "--dpi", "36", "--out", "{OUT}",
        ],
    },
    OperationDefinition {
        name: "inspect_invalid",
        fixture: FixtureKind::UnsupportedBin,
        reference: None,
        cacheable: false,
        artifact: false,
        expectation: OpExpectation::TypedError {
            exit: 10,
            code: "UNSUPPORTED_FORMAT",
        },
        template: &["inspect", "{DOC}"],
    },
];

fn check_maximum(
    violations: &mut Vec<String>,
    scenario: &str,
    metric: &str,
    actual: f64,
    maximum: f64,
) {
    if actual > maximum {
        violations.push(format!(
            "{scenario}.{metric} was {actual:.3}, maximum is {maximum:.3}"
        ));
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OperationBudgets {
    schema: String,
    reference: ReferenceEnvironment,
    iterations: u32,
    operations: Vec<OperationBudget>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OperationBudget {
    name: String,
    document: String,
    mode: String,
    max_wall_ms: Option<f64>,
    max_stdout_bytes: Option<u64>,
    max_peak_memory_bytes: Option<u64>,
}

#[derive(Debug, Serialize)]
struct OperationSample {
    operation: String,
    document: String,
    document_bytes: u64,
    mode: String,
    wall_ms: f64,
    stdout_bytes: u64,
    stdout_sha256: String,
    stderr_sha256: String,
    exit_code: i64,
    peak_memory_bytes: Option<u64>,
    artifact_sha256: Option<String>,
}

#[derive(Debug, Serialize)]
struct OperationReport {
    schema: &'static str,
    engine: &'static str,
    host: HostEnvironment,
    iterations: u32,
    operations: Vec<OperationSample>,
}

fn operation_fixture_path(root: &Path, kind: FixtureKind) -> TaskResult<PathBuf> {
    let path = match kind {
        FixtureKind::SampleDocx => root.join("fixtures/validation/sample_headings.docx"),
        FixtureKind::SampleTablesDocx => root.join("fixtures/validation/sample_tables.docx"),
        FixtureKind::SampleRenderPdf => root.join("fixtures/validation/sample_render.pdf"),
        FixtureKind::SyntheticTablePdf => root.join("fixtures/validation/synthetic_table.pdf"),
        FixtureKind::UnsupportedBin => root.join("fixtures/validation/unsupported.bin"),
        FixtureKind::ReportDocx => root.join("fixtures/validation/sample_report.docx"),
        FixtureKind::GeneratedDocx { .. }
        | FixtureKind::GeneratedPdf { .. }
        | FixtureKind::LargeImagePdf { .. } => {
            return Err(failure("operation matrix uses checked-in fixtures only"));
        }
    };
    if !path.is_file() {
        return Err(failure(format!(
            "operation fixture does not exist: {}",
            path.display()
        )));
    }
    Ok(path)
}

fn docsight_binary() -> TaskResult<PathBuf> {
    let directory = std::env::current_exe()?
        .parent()
        .ok_or_else(|| failure("benchmark runner has no binary directory"))?
        .to_path_buf();
    let name = if cfg!(windows) {
        "docsight.exe"
    } else {
        "docsight"
    };
    let binary = directory.join(name);
    if !binary.is_file() {
        return Err(failure(format!(
            "docsight binary is missing next to the benchmark runner: {}",
            binary.display()
        )));
    }
    Ok(binary)
}

fn resolve_operation_args(
    definition: &OperationDefinition,
    document: &Path,
    reference: Option<&Path>,
    output: Option<&Path>,
    cache: Option<&Path>,
) -> TaskResult<Vec<String>> {
    let mut args = Vec::with_capacity(definition.template.len() + 2);
    args.push("--agent".to_owned());
    for token in definition.template {
        let mut rendered = token.to_string();
        if rendered.contains("{DOC}") {
            rendered = rendered.replace(
                "{DOC}",
                document
                    .to_str()
                    .ok_or_else(|| failure("operation document path is not UTF-8"))?,
            );
        }
        if rendered.contains("{REF}") {
            let reference = reference
                .and_then(|path| path.to_str())
                .ok_or_else(|| failure("operation reference is unavailable"))?;
            rendered = rendered.replace("{REF}", reference);
        }
        if rendered.contains("{OUT}") {
            let output = output
                .and_then(|path| path.to_str())
                .ok_or_else(|| failure("operation output path is unavailable"))?;
            rendered = rendered.replace("{OUT}", output);
        }
        if rendered.contains("{CACHE}") {
            let cache = cache
                .and_then(|path| path.to_str())
                .ok_or_else(|| failure("operation cache directory is unavailable"))?;
            rendered = rendered.replace("{CACHE}", cache);
        }
        if rendered.contains('{') {
            return Err(failure(format!(
                "operation {} has an unresolved placeholder",
                definition.name
            )));
        }
        args.push(rendered);
    }
    if cache.is_some() {
        args.push("--cache-dir".to_owned());
        args.push(
            cache
                .and_then(|path| path.to_str())
                .ok_or_else(|| failure("operation cache directory is unavailable"))?
                .to_owned(),
        );
    }
    Ok(args)
}

struct ProcessSample {
    wall_ns: u64,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: i64,
    peak_memory_bytes: Option<u64>,
}

fn spawn_operation(binary: &Path, args: &[String], work: &Path) -> TaskResult<ProcessSample> {
    let started = Instant::now();
    let child = Command::new(binary)
        .args(args)
        .current_dir(work)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (output, peak_memory_bytes) = wait_with_output_and_peak_memory(child)?;
    if supports_peak_memory() && peak_memory_bytes == 0 {
        return Err(failure("operation peak memory could not be measured"));
    }
    let wall_ns = duration_ns(started.elapsed())?;
    let exit_code = output
        .status
        .code()
        .ok_or_else(|| failure("operation process has no exit code"))? as i64;
    Ok(ProcessSample {
        wall_ns,
        stdout: output.stdout,
        stderr: output.stderr,
        exit_code,
        peak_memory_bytes: (peak_memory_bytes > 0).then_some(peak_memory_bytes),
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct MeasureInputs<'a> {
    binary: &'a Path,
    definition: &'static OperationDefinition,
    document: &'a Path,
    reference: Option<&'a Path>,
    work: &'a Path,
    cache: Option<&'a Path>,
    mode: &'static str,
    iterations: u32,
}

fn measure_operation(inputs: &MeasureInputs<'_>) -> TaskResult<Vec<OperationSample>> {
    let MeasureInputs {
        binary,
        definition,
        document,
        reference,
        work,
        cache,
        mode,
        iterations,
    } = inputs;
    let document_bytes = std::fs::metadata(document)?.len();
    let mut samples = Vec::new();
    for _iteration in 0..*iterations {
        let output = if definition.artifact {
            Some(work.join(format!("{}-{mode}.png", definition.name)))
        } else {
            None
        };
        let args =
            resolve_operation_args(definition, document, *reference, output.as_deref(), *cache)?;
        let sample = spawn_operation(binary, &args, work)?;
        if let OpExpectation::TypedError { code, .. } = definition.expectation {
            let envelope: serde_json::Value = serde_json::from_slice(&sample.stderr)?;
            let actual = envelope
                .pointer("/error/code")
                .and_then(|value| value.as_str())
                .ok_or_else(|| {
                    failure(format!(
                        "operation {} error envelope misses its code",
                        definition.name
                    ))
                })?;
            if actual != code {
                return Err(failure(format!(
                    "operation {} reported {actual} instead of {code}",
                    definition.name
                )));
            }
        }
        let expected_exit = match definition.expectation {
            OpExpectation::Success => 0,
            OpExpectation::TypedError { exit, .. } => exit,
        };
        if sample.exit_code != expected_exit {
            return Err(failure(format!(
                "operation {} in {mode} mode exited {}: {}",
                definition.name,
                sample.exit_code,
                String::from_utf8_lossy(&sample.stderr).trim()
            )));
        }
        let artifact_sha256 = output
            .as_deref()
            .map(std::fs::read)
            .transpose()?
            .as_deref()
            .map(sha256_hex);
        samples.push((sample, artifact_sha256));
    }
    let mut reports = Vec::with_capacity(samples.len());
    for (sample, artifact_sha256) in &samples {
        reports.push(OperationSample {
            operation: definition.name.to_owned(),
            document: document
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| failure("operation document has no file name"))?
                .to_owned(),
            document_bytes,
            mode: (*mode).to_owned(),
            wall_ms: milliseconds(sample.wall_ns),
            stdout_bytes: u64::try_from(sample.stdout.len())?,
            stdout_sha256: sha256_hex(&sample.stdout),
            stderr_sha256: sha256_hex(&sample.stderr),
            exit_code: sample.exit_code,
            peak_memory_bytes: sample.peak_memory_bytes,
            artifact_sha256: artifact_sha256.clone(),
        });
    }
    Ok(reports)
}

fn check_operation_samples(
    definition: &OperationDefinition,
    mode: &str,
    samples: &[OperationSample],
) -> TaskResult<()> {
    let expected_exit = match definition.expectation {
        OpExpectation::Success => 0,
        OpExpectation::TypedError { exit, .. } => exit,
    };
    let first = samples
        .first()
        .ok_or_else(|| failure(format!("operation {} produced no samples", definition.name)))?;
    if first.exit_code != expected_exit {
        return Err(failure(format!(
            "operation {} in {mode} mode exited {}",
            definition.name, first.exit_code
        )));
    }
    for sample in &samples[1..] {
        if sample.exit_code != expected_exit
            || sample.stdout_sha256 != first.stdout_sha256
            || sample.stderr_sha256 != first.stderr_sha256
            || sample.artifact_sha256 != first.artifact_sha256
        {
            return Err(failure(format!(
                "operation {} in {mode} mode is not deterministic",
                definition.name
            )));
        }
    }
    Ok(())
}

fn validate_operation_budgets(budgets: &OperationBudgets) -> TaskResult<()> {
    if budgets.schema != OP_BUDGET_SCHEMA {
        return Err(failure(format!(
            "unexpected operation budget schema: {}",
            budgets.schema
        )));
    }
    if budgets.iterations < 2 {
        return Err(failure(
            "operation budgets need at least two iterations for warm runs",
        ));
    }
    let expected = OPERATIONS
        .iter()
        .flat_map(|operation| {
            let mut modes = vec![format!("{}:cold", operation.name)];
            if operation.cacheable {
                modes.push(format!("{}:warm", operation.name));
            }
            modes
        })
        .collect::<BTreeSet<_>>();
    let actual = budgets
        .operations
        .iter()
        .map(|entry| format!("{}:{}", entry.name, entry.mode))
        .collect::<BTreeSet<_>>();
    if expected != actual || actual.len() != budgets.operations.len() {
        return Err(failure(
            "operation budgets must contain every operation mode exactly once",
        ));
    }
    for entry in &budgets.operations {
        if entry.mode != "cold" && entry.mode != "warm" {
            return Err(failure(format!(
                "operation budget mode must be cold or warm: {}",
                entry.name
            )));
        }
        if entry
            .max_wall_ms
            .is_some_and(|limit| !limit.is_finite() || limit <= 0.0)
        {
            return Err(failure(format!(
                "operation wall budget must be positive: {}",
                entry.name
            )));
        }
    }
    Ok(())
}

fn operation_violations(
    report: &OperationReport,
    budgets: &OperationBudgets,
) -> TaskResult<Vec<String>> {
    let host_matches = report.host.os == budgets.reference.os
        && report.host.architecture == budgets.reference.architecture;
    let mut indexed: BTreeMap<(&str, &str), &OperationSample> = BTreeMap::new();
    for sample in &report.operations {
        if indexed
            .insert((sample.operation.as_str(), sample.mode.as_str()), sample)
            .is_some()
        {
            return Err(failure(format!(
                "duplicate operation report: {}:{}",
                sample.operation, sample.mode
            )));
        }
    }
    let mut violations = Vec::new();
    for entry in &budgets.operations {
        let sample = indexed
            .get(&(entry.name.as_str(), entry.mode.as_str()))
            .ok_or_else(|| failure(format!("missing operation report: {}", entry.name)))?;
        if sample.document != entry.document {
            return Err(failure(format!(
                "operation {} ran on {} instead of {}",
                entry.name, sample.document, entry.document
            )));
        }
        if let Some(maximum) = entry.max_stdout_bytes {
            check_maximum(
                &mut violations,
                &format!("{}:{}", entry.name, entry.mode),
                "stdout_bytes",
                sample.stdout_bytes as f64,
                maximum as f64,
            );
        }
        if host_matches {
            if let Some(maximum) = entry.max_wall_ms {
                check_maximum(
                    &mut violations,
                    &format!("{}:{}", entry.name, entry.mode),
                    "wall_ms",
                    sample.wall_ms,
                    maximum,
                );
            }
            if let (Some(actual), Some(maximum)) =
                (sample.peak_memory_bytes, entry.max_peak_memory_bytes)
            {
                check_maximum(
                    &mut violations,
                    &format!("{}:{}", entry.name, entry.mode),
                    "peak_memory_bytes",
                    actual as f64,
                    maximum as f64,
                );
            }
        }
    }
    Ok(violations)
}

fn run_operation_command(arguments: Vec<String>) -> TaskResult<()> {
    let mut check = false;
    let mut budgets_path = PathBuf::from("benchmarks/ds18-operations.json");
    let mut output_path = None;
    let mut iterations_override = None;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--check" => check = true,
            "--budgets" => {
                index += 1;
                budgets_path = PathBuf::from(
                    arguments
                        .get(index)
                        .ok_or_else(|| failure("--budgets requires a path"))?,
                );
            }
            "--output" => {
                index += 1;
                output_path = Some(PathBuf::from(
                    arguments
                        .get(index)
                        .ok_or_else(|| failure("--output requires a path"))?,
                ));
            }
            "--iterations" => {
                index += 1;
                iterations_override = Some(
                    arguments
                        .get(index)
                        .ok_or_else(|| failure("--iterations requires a value"))?
                        .parse::<u32>()
                        .map_err(|_| failure("--iterations must be a positive integer"))?,
                );
            }
            argument => {
                return Err(failure(format!("unknown operations argument: {argument}")));
            }
        }
        index += 1;
    }
    let budgets = read_operation_budgets(&budgets_path)?;
    validate_operation_budgets(&budgets)?;
    let iterations = iterations_override.unwrap_or(budgets.iterations);
    if iterations < 2 {
        return Err(failure(
            "operation measurement needs at least two iterations",
        ));
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or_else(|| failure("xtask has no workspace parent"))?
        .to_path_buf();
    let binary = docsight_binary()?;
    let work = tempfile::tempdir()?;
    let cache_root = tempfile::tempdir()?;
    let mut samples = Vec::new();
    let total = OPERATIONS.len();
    for (index, definition) in OPERATIONS.iter().enumerate() {
        eprintln!(
            "benchmark operations: {}/{} {}",
            index + 1,
            total,
            definition.name
        );
        let document = operation_fixture_path(&root, definition.fixture)?;
        let reference = definition
            .reference
            .map(|kind| operation_fixture_path(&root, kind))
            .transpose()?;
        let cold = measure_operation(&MeasureInputs {
            binary: &binary,
            definition,
            document: &document,
            reference: reference.as_deref(),
            work: work.path(),
            cache: None,
            mode: "cold",
            iterations,
        })?;
        check_operation_samples(definition, "cold", &cold)?;
        samples.push(collapse_operation(&cold, false)?);
        if definition.cacheable {
            let cache = cache_root.path().join(definition.name);
            std::fs::create_dir_all(&cache)?;
            let warm = measure_operation(&MeasureInputs {
                binary: &binary,
                definition,
                document: &document,
                reference: reference.as_deref(),
                work: work.path(),
                cache: Some(&cache),
                mode: "warm",
                iterations,
            })?;
            check_operation_samples(definition, "warm", &warm)?;
            let cold_sample = samples
                .iter()
                .find(|sample| sample.operation == definition.name && sample.mode == "cold")
                .ok_or_else(|| failure(format!("missing cold report: {}", definition.name)))?;
            for sample in &warm {
                if sample.stdout_sha256 != cold_sample.stdout_sha256 {
                    return Err(failure(format!(
                        "operation {} warm output differs from cold output",
                        definition.name
                    )));
                }
            }
            samples.push(collapse_operation(&warm, true)?);
        }
    }
    let report = OperationReport {
        schema: OP_REPORT_SCHEMA,
        engine: env!("CARGO_PKG_VERSION"),
        host: HostEnvironment {
            os: std::env::consts::OS,
            architecture: std::env::consts::ARCH,
            profile: "release",
        },
        iterations,
        operations: samples,
    };
    let encoded = serde_json::to_vec_pretty(&report)?;
    if let Some(path) = output_path {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, &encoded)?;
    }
    io::stdout().lock().write_all(&encoded)?;
    io::stdout().lock().write_all(b"\n")?;
    if check {
        let violations = operation_violations(&report, &budgets)?;
        if !violations.is_empty() {
            return Err(failure(format!(
                "operation budget violations:\n{}",
                violations.join("\n")
            )));
        }
    }
    Ok(())
}

fn collapse_operation(
    samples: &[OperationSample],
    skip_first: bool,
) -> TaskResult<OperationSample> {
    let window = if skip_first { &samples[1..] } else { samples };
    let first = samples
        .first()
        .ok_or_else(|| failure("operation produced no samples"))?;
    if skip_first && window.is_empty() {
        return Err(failure(
            "warm operation needs iterations beyond its cache miss",
        ));
    }
    let mut walls: Vec<u64> = window
        .iter()
        .map(|sample| {
            u64::try_from((sample.wall_ms * 1_000_000.0).round() as i64)
                .map_err(|_| failure("operation wall time overflow"))
        })
        .collect::<TaskResult<_>>()?;
    walls.sort_unstable();
    let wall_ms = walls[walls.len() / 2] as f64 / 1_000_000.0;
    let mut peak_memory_bytes = None;
    for sample in window {
        match (peak_memory_bytes, sample.peak_memory_bytes) {
            (None, None) => {}
            (None, Some(peak)) => peak_memory_bytes = Some(peak),
            (Some(seen), Some(peak)) => peak_memory_bytes = Some(seen.max(peak)),
            _ => {
                return Err(failure("operation peak-memory measurement was not stable"));
            }
        }
    }
    Ok(OperationSample {
        operation: first.operation.clone(),
        document: first.document.clone(),
        document_bytes: first.document_bytes,
        mode: first.mode.clone(),
        wall_ms,
        stdout_bytes: first.stdout_bytes,
        stdout_sha256: first.stdout_sha256.clone(),
        stderr_sha256: first.stderr_sha256.clone(),
        exit_code: first.exit_code,
        peak_memory_bytes,
        artifact_sha256: first.artifact_sha256.clone(),
    })
}

fn read_operation_budgets(path: &Path) -> TaskResult<OperationBudgets> {
    let bytes = std::fs::read(path)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn build_docx(blocks: usize) -> TaskResult<Vec<u8>> {
    let mut document = String::from(
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
    );
    for index in 0..blocks {
        write!(
            document,
            "<w:p><w:r><w:t>Performance block {index:05}</w:t></w:r></w:p>"
        )?;
    }
    document.push_str(
        r#"<w:sectPr><w:pgSz w:w="12240" w:h="15840"/><w:pgMar w:top="720" w:right="720" w:bottom="720" w:left="720"/></w:sectPr></w:body></w:document>"#,
    );
    let cursor = io::Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
    )?;
    writer.start_file("_rels/.rels", options)?;
    writer.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
    )?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    Ok(writer.finish()?.into_inner())
}

fn build_multipage_pdf(pages: usize) -> TaskResult<Vec<u8>> {
    if pages == 0 {
        return Err(failure("generated PDF page count must be positive"));
    }
    let image_number = pages
        .checked_add(3)
        .ok_or_else(|| failure("generated PDF object count overflow"))?;
    let content_number = pages
        .checked_add(4)
        .ok_or_else(|| failure("generated PDF object count overflow"))?;
    let mut kids = String::new();
    let mut objects = Vec::with_capacity(pages.saturating_add(4));
    objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
    for index in 0..pages {
        write!(kids, "{} 0 R ", index + 3)?;
    }
    objects.push(format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>").into_bytes());
    for _ in 0..pages {
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /XObject << /Im1 {image_number} 0 R >> >> /Contents {content_number} 0 R >>"
            )
            .into_bytes(),
        );
    }
    objects.push(
        b"<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 /Length 1 >>\nstream\n\x7f\nendstream"
            .to_vec(),
    );
    let content = b"q 120 0 0 40 10 20 cm /Im1 Do Q 0.1 0.1 0.1 RG 1 w 10 15 m 180 15 l S";
    let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    stream.extend_from_slice(content);
    stream.extend_from_slice(b"\nendstream");
    objects.push(stream);
    assemble_pdf(objects)
}

fn build_large_image_pdf(width: u32, height: u32) -> TaskResult<Vec<u8>> {
    let image_bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| failure("generated image size overflow"))?;
    let image_size = usize::try_from(image_bytes)?;
    let mut image = format!(
        "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {image_size} >>\nstream\n"
    )
    .into_bytes();
    image.resize(
        image
            .len()
            .checked_add(image_size)
            .ok_or_else(|| failure("generated image buffer overflow"))?,
        127,
    );
    image.extend_from_slice(b"\nendstream");
    let content = b"q 200 0 0 100 0 0 cm /Im1 Do Q";
    let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    stream.extend_from_slice(content);
    stream.extend_from_slice(b"\nendstream");
    assemble_pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /XObject << /Im1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
        image,
        stream,
    ])
}

fn build_large_canvas_pdf(width_pt: u32, height_pt: u32) -> TaskResult<Vec<u8>> {
    let content = format!(
        "0.2 0.3 0.5 RG 4 w 120 120 {} {} re S 0.85 0.88 0.92 rg 240 {} {} 180 re f 0.15 0.25 0.45 rg 240 {} {} 180 re f 0.25 0.35 0.55 rg 240 240 {} 180 re f 0.7 0.2 0.2 RG 6 w 120 120 m {} {} l S",
        width_pt.saturating_sub(240),
        height_pt.saturating_sub(240),
        height_pt.saturating_sub(420),
        width_pt.saturating_sub(480),
        height_pt / 2,
        width_pt.saturating_sub(480),
        width_pt.saturating_sub(480),
        width_pt.saturating_sub(120),
        height_pt.saturating_sub(120),
    );
    let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    stream.extend_from_slice(content.as_bytes());
    stream.extend_from_slice(b"\nendstream");
    assemble_pdf(vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width_pt} {height_pt}] /Resources << >> /Contents 4 0 R >>"
        )
        .into_bytes(),
        stream,
    ])
}

fn assemble_pdf(objects: Vec<Vec<u8>>) -> TaskResult<Vec<u8>> {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        pdf.extend_from_slice(object);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets {
        if offset > 9_999_999_999 {
            return Err(failure("generated PDF xref offset exceeds classic format"));
        }
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    Ok(pdf)
}

fn median(values: impl Iterator<Item = u64>) -> TaskResult<u64> {
    let mut values = values.collect::<Vec<_>>();
    if values.is_empty() {
        return Err(failure("cannot compute the median of no samples"));
    }
    values.sort_unstable();
    Ok(values[values.len() / 2])
}

fn median_optional(values: impl Iterator<Item = Option<u64>>) -> TaskResult<Option<u64>> {
    let values = values.collect::<Vec<_>>();
    if values.iter().all(Option::is_none) {
        return Ok(None);
    }
    if values.iter().any(Option::is_none) {
        return Err(failure("optional benchmark metric was not stable"));
    }
    median(values.into_iter().flatten()).map(Some)
}

fn duration_ns(duration: Duration) -> TaskResult<u64> {
    u64::try_from(duration.as_nanos()).map_err(Into::into)
}

fn milliseconds(nanoseconds: u64) -> f64 {
    nanoseconds as f64 / 1_000_000.0
}

fn rate(count: u64, nanoseconds: u64) -> f64 {
    if nanoseconds == 0 {
        return count as f64;
    }
    count as f64 * 1_000_000_000.0 / nanoseconds as f64
}

fn failure(message: impl Into<String>) -> Box<dyn Error> {
    Box::new(io::Error::other(message.into()))
}

#[cfg(test)]
mod tests {
    use super::{
        BUDGET_SCHEMA, OP_BUDGET_SCHEMA, OPERATIONS, OperationBudgets, PerformanceBudgets,
        SCENARIOS, build_docx, build_multipage_pdf, resolve_operation_args, validate_budgets,
        validate_operation_budgets,
    };
    use docsight_core::DocumentSource;
    use docsight_ooxml::parse_docx;
    use docsight_pdf::PdfDocument;

    #[test]
    fn versioned_budgets_cover_every_scenario() -> Result<(), Box<dyn std::error::Error>> {
        let budgets: PerformanceBudgets =
            serde_json::from_str(include_str!("../../benchmarks/ds9-budgets.json"))?;
        assert_eq!(budgets.schema, BUDGET_SCHEMA);
        validate_budgets(&budgets)?;
        assert_eq!(budgets.scenarios.len(), SCENARIOS.len());
        Ok(())
    }

    #[test]
    fn generated_scale_fixtures_are_parseable() -> Result<(), Box<dyn std::error::Error>> {
        let source = DocumentSource::from_bytes(build_multipage_pdf(1_000)?)?;
        assert_eq!(PdfDocument::open(&source)?.page_count(), 1_000);

        let source = DocumentSource::from_bytes(build_docx(5_000)?)?;
        assert_eq!(parse_docx(&source)?.blocks.len(), 5_000);

        let canvas = DocumentSource::from_bytes(super::build_large_canvas_pdf(10_000, 10_000)?)?;
        assert_eq!(PdfDocument::open(&canvas)?.page_count(), 1);

        Ok(())
    }

    #[test]
    fn allocation_budgets_are_validated_and_enforced() -> Result<(), Box<dyn std::error::Error>> {
        let mut budgets: PerformanceBudgets =
            serde_json::from_str(include_str!("../../benchmarks/ds9-budgets.json"))?;
        budgets.scenarios[0].maximum_alloc_count = Some(0);
        assert!(validate_budgets(&budgets).is_err());
        budgets.scenarios[0].maximum_alloc_count = Some(10);
        budgets.scenarios[0].maximum_total_allocated_bytes = Some(100);
        budgets.scenarios[0].maximum_peak_live_bytes = Some(50);
        validate_budgets(&budgets)?;
        let report = super::PerformanceReport {
            schema: super::REPORT_SCHEMA,
            engine: env!("CARGO_PKG_VERSION"),
            host: super::HostEnvironment {
                os: "linux",
                architecture: "x86_64",
                profile: "release",
            },
            scenarios: budgets
                .scenarios
                .iter()
                .map(|budget| super::ScenarioReport {
                    name: budget.name.clone(),
                    document_class: "test".to_owned(),
                    workload: "test".to_owned(),
                    iterations: 1,
                    input_size_bytes: 1,
                    parse_time_ms: 1.0,
                    layout_time_ms: Some(1.0),
                    normalize_time_ms: None,
                    render_time_ms: 1.0,
                    wall_time_ms: 1.0,
                    peak_memory_bytes: 1024,
                    output_size_bytes: 1,
                    ir_size_bytes: 1,
                    png_size_bytes: 0,
                    pages: budget.minimum_pages,
                    objects: budget.minimum_objects,
                    objects_per_second: budget.minimum_objects_per_second + 1.0,
                    pages_per_second: budget.minimum_pages_per_second + 1.0,
                    allocations: (budget.name == budgets.scenarios[0].name).then_some(
                        super::alloc_stats::AllocSnapshot {
                            alloc_count: 11,
                            realloc_count: 0,
                            dealloc_count: 0,
                            total_allocated_bytes: 101,
                            live_bytes: 51,
                            peak_live_bytes: 51,
                        },
                    ),
                })
                .collect(),
        };
        let violations = super::budget_violations(&report, &budgets)?;
        assert_eq!(violations.len(), 3);
        Ok(())
    }

    fn operation_entry_count() -> usize {
        OPERATIONS
            .iter()
            .map(|operation| usize::from(operation.cacheable) + 1)
            .sum()
    }

    #[test]
    fn operation_budgets_cover_every_entry() -> Result<(), Box<dyn std::error::Error>> {
        let budgets: OperationBudgets =
            serde_json::from_str(include_str!("../../benchmarks/ds18-operations.json"))?;
        assert_eq!(budgets.schema, OP_BUDGET_SCHEMA);
        validate_operation_budgets(&budgets)?;
        assert_eq!(budgets.operations.len(), operation_entry_count());
        Ok(())
    }

    #[test]
    fn operation_budgets_reject_unknown_and_duplicate_entries()
    -> Result<(), Box<dyn std::error::Error>> {
        let template = serde_json::from_str::<OperationBudgets>(include_str!(
            "../../benchmarks/ds18-operations.json"
        ))?;
        let mut unknown = template
            .operations
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "name": entry.name,
                    "document": entry.document,
                    "mode": entry.mode,
                    "max_wall_ms": entry.max_wall_ms,
                    "max_stdout_bytes": entry.max_stdout_bytes,
                    "max_peak_memory_bytes": entry.max_peak_memory_bytes,
                })
            })
            .collect::<Vec<_>>();
        unknown.push(serde_json::json!({
            "name": "vaporize",
            "document": "sample_tables.docx",
            "mode": "cold",
            "max_wall_ms": 1.0,
            "max_stdout_bytes": 1,
            "max_peak_memory_bytes": null,
        }));
        let unknown = serde_json::json!({
            "schema": OP_BUDGET_SCHEMA,
            "reference": {"os": "linux", "architecture": "x86_64", "profile": "release", "rust": "1.96.0"},
            "iterations": 3,
            "operations": unknown,
        });
        let unknown: OperationBudgets = serde_json::from_value(unknown)?;
        assert!(validate_operation_budgets(&unknown).is_err());
        let mut duplicate = template
            .operations
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "name": entry.name,
                    "document": entry.document,
                    "mode": entry.mode,
                    "max_wall_ms": entry.max_wall_ms,
                    "max_stdout_bytes": entry.max_stdout_bytes,
                    "max_peak_memory_bytes": entry.max_peak_memory_bytes,
                })
            })
            .collect::<Vec<_>>();
        duplicate.push(duplicate[0].clone());
        let duplicate = serde_json::json!({
            "schema": OP_BUDGET_SCHEMA,
            "reference": {"os": "linux", "architecture": "x86_64", "profile": "release", "rust": "1.96.0"},
            "iterations": 3,
            "operations": duplicate,
        });
        let duplicate: OperationBudgets = serde_json::from_value(duplicate)?;
        assert!(validate_operation_budgets(&duplicate).is_err());
        Ok(())
    }

    #[test]
    fn operation_templates_resolve_placeholders_deterministically()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::path::Path;
        let diff = OPERATIONS
            .iter()
            .find(|operation| operation.name == "diff_pair")
            .ok_or("diff_pair is missing")?;
        let first = resolve_operation_args(
            diff,
            Path::new("a.docx"),
            Some(Path::new("b.docx")),
            None,
            None,
        )?;
        let second = resolve_operation_args(
            diff,
            Path::new("a.docx"),
            Some(Path::new("b.docx")),
            None,
            None,
        )?;
        assert_eq!(first, second);
        assert_eq!(first[1], "diff");
        assert!(resolve_operation_args(diff, Path::new("a.docx"), None, None, None).is_err());
        Ok(())
    }
}
