use crate::{
    PreparedDocument, RenderRequest, RenderTarget, glyph_coverage_prepared,
    render_prepared_to_writer,
};
use docsight_core::{
    BlockKind, ByteSource, DEFAULT_IO_WINDOW_BYTES, Diagnostic, DiagnosticSeverity, DocsightError,
    Document, DocumentFormat, DocumentSource, EvidenceRecord, FileByteSource, ObjectId, Rect,
    ResourceKind, SliceSource, anonymous_temp_file, compute_evidence, write_file_atomic,
};
use docsight_layout::{LaidOutPage, ShapeGeometryKind, ShapeLayout};
use docsight_pdf::{
    PdfTraceClip, PdfTraceDisplayOperation, PdfTraceFillRule, PdfTraceLineCap, PdfTraceLineJoin,
    PdfTracePage, PdfTracePathSegment, PdfTraceResourceKind,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufReader, BufWriter, Cursor, Read, Seek, Write};
use std::path::Path;
use std::sync::Arc;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const TRACE_SCHEMA: &str = "docsight.trace/v2";
const PROOF_BUNDLE_SCHEMA: &str = "docsight.proof-bundle/v2";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ArtifactLimits {
    pub max_document_bytes: Option<u64>,
}

fn validate_document_size(
    actual: u64,
    limits: ArtifactLimits,
    resource: &str,
) -> Result<(), DocsightError> {
    if let Some(limit) = limits.max_document_bytes
        && actual > limit
    {
        return Err(DocsightError::ResourceLimit {
            resource: resource.to_owned(),
            limit,
        });
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TraceSelector {
    Page { page: u32 },
    Region { page: u32, bbox: Rect },
    Object { id: String },
}

impl TraceSelector {
    fn from_render_target(target: &RenderTarget) -> Self {
        match target {
            RenderTarget::Page { page } => Self::Page { page: *page },
            RenderTarget::Region { page, bbox } => Self::Region {
                page: *page,
                bbox: *bbox,
            },
            RenderTarget::Object { id } => Self::Object { id: id.clone() },
        }
    }

    fn to_render_target(&self) -> RenderTarget {
        match self {
            Self::Page { page } => RenderTarget::Page { page: *page },
            Self::Region { page, bbox } => RenderTarget::Region {
                page: *page,
                bbox: *bbox,
            },
            Self::Object { id } => RenderTarget::Object { id: id.clone() },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceTarget {
    pub selector: TraceSelector,
    pub page: u32,
    pub bbox: Rect,
    pub dpi: u16,
}

impl TraceTarget {
    fn to_request(&self) -> RenderRequest {
        RenderRequest {
            target: self.selector.to_render_target(),
            dpi: self.dpi,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceSource {
    pub document_id: String,
    pub document_sha256: String,
    pub format: DocumentFormat,
    pub bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReproductionFingerprint {
    pub engine: String,
    pub ooxml_engine: String,
    pub pdf_engine: String,
    pub raster_engine: String,
    pub fonts: String,
    pub layout_profile: String,
    pub result_fingerprint: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceResource {
    pub id: String,
    pub kind: TraceResourceKind,
    pub name: String,
    pub target: String,
    pub content_sha256: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceResourceKind {
    Font,
    Image,
    Relationship,
    EmbeddedObject,
    GraphicsState,
    XObject,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceGlyphRun {
    pub text_sha256: String,
    pub bbox: Rect,
    pub font_size_pt: f32,
    pub font_name: String,
    pub bold: bool,
    pub color_argb: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TraceDisplayOperation {
    Text {
        text_sha256: String,
        bbox: Rect,
        font_size_pt: f32,
        font_name: String,
        bold: bool,
        color_argb: u32,
        stroke_color_argb: u32,
        stroke_width_pt: f32,
        render_mode: u8,
        mirrored_x: bool,
        clips: Vec<PdfTraceClip>,
    },
    Border {
        bbox: Rect,
        color_argb: u32,
    },
    Fill {
        path: Vec<PdfTracePathSegment>,
        color_argb: u32,
        fill_rule: PdfTraceFillRule,
        clips: Vec<PdfTraceClip>,
    },
    Stroke {
        path: Vec<PdfTracePathSegment>,
        color_argb: u32,
        width_pt: f32,
        line_cap: PdfTraceLineCap,
        line_join: PdfTraceLineJoin,
        miter_limit: f32,
        dash_pattern_pt: Vec<f32>,
        dash_phase_pt: f32,
        clips: Vec<PdfTraceClip>,
    },
    Figure {
        bbox: Rect,
        resource_name: String,
        clips: Vec<PdfTraceClip>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceDisplayList {
    pub page: u32,
    pub page_bbox: Rect,
    pub operations: Vec<TraceDisplayOperation>,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceTableSizing {
    pub object_id: String,
    pub page: u32,
    pub bbox: Option<Rect>,
    pub rows: u32,
    pub columns: u32,
    pub column_widths_pt: Option<Vec<f32>>,
    pub detector: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TracePaginationDecision {
    pub object_id: String,
    pub kind: BlockKind,
    pub page: u32,
    pub bbox: Option<Rect>,
    pub reading_order: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceDecisionCoverage {
    pub resolved_resources: TraceDecisionStatus,
    pub glyph_metrics: TraceDecisionStatus,
    pub line_breaks: TraceDecisionStatus,
    pub table_sizing: TraceDecisionStatus,
    pub pagination: TraceDecisionStatus,
    pub display_list_operations: TraceDecisionStatus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceDecisionStatus {
    Verified,
    NotApplicable,
    Unavailable,
}

impl TraceDecisionCoverage {
    fn unavailable_names(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.resolved_resources == TraceDecisionStatus::Unavailable {
            names.push("resolved_resources");
        }
        if self.glyph_metrics == TraceDecisionStatus::Unavailable {
            names.push("glyph_metrics");
        }
        if self.line_breaks == TraceDecisionStatus::Unavailable {
            names.push("line_breaks");
        }
        if self.table_sizing == TraceDecisionStatus::Unavailable {
            names.push("table_sizing");
        }
        if self.pagination == TraceDecisionStatus::Unavailable {
            names.push("pagination");
        }
        if self.display_list_operations == TraceDecisionStatus::Unavailable {
            names.push("display_list_operations");
        }
        names
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceRaster {
    pub page: u32,
    pub dpi: u16,
    pub bbox: Rect,
    pub width_px: u32,
    pub height_px: u32,
    pub media_type: String,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceManifest {
    pub schema: String,
    pub source: TraceSource,
    pub fingerprint: ReproductionFingerprint,
    pub target: TraceTarget,
    pub decision_coverage: TraceDecisionCoverage,
    pub resources: Vec<TraceResource>,
    pub glyph_runs: Vec<TraceGlyphRun>,
    pub table_sizing: Vec<TraceTableSizing>,
    pub pagination: Vec<TracePaginationDecision>,
    pub display_list: TraceDisplayList,
    pub raster: TraceRaster,
    pub warnings: Vec<Diagnostic>,
}

#[derive(Clone)]
enum SourceData {
    Bytes {
        bytes: Vec<u8>,
        sha256: String,
    },
    Stream {
        source: Arc<dyn ByteSource>,
        sha256: String,
        len: u64,
    },
}

impl SourceData {
    fn from_document_source(source: &DocumentSource) -> Self {
        Self::Stream {
            source: Arc::clone(source.source()),
            sha256: source.sha256().to_owned(),
            len: source.size_bytes(),
        }
    }

    fn from_bytes(bytes: Vec<u8>) -> Self {
        let sha256 = sha256_hex(&bytes);
        Self::Bytes { bytes, sha256 }
    }

    fn from_file(file: File, sha256: String, len: u64) -> Self {
        Self::Stream {
            source: Arc::new(FileByteSource::from_shared_file(Arc::new(file), len, None)),
            sha256,
            len,
        }
    }

    fn stream_equals(&self, other: &Self) -> Result<bool, DocsightError> {
        if self.len() != other.len() || self.sha256() != other.sha256() {
            return Ok(false);
        }
        let total = self.len();
        let mut left_buf = [0_u8; DEFAULT_IO_WINDOW_BYTES];
        let mut right_buf = [0_u8; DEFAULT_IO_WINDOW_BYTES];
        let mut offset = 0_u64;
        while offset < total {
            let take = usize::try_from((total - offset).min(left_buf.len() as u64))
                .map_err(|_| artifact_read_error(std::io::Error::other("chunk exceeds usize")))?;
            let left = self.read_exact_window(offset, &mut left_buf[..take])?;
            let right = other.read_exact_window(offset, &mut right_buf[..take])?;
            if left != right {
                return Ok(false);
            }
            offset =
                offset
                    .checked_add(take as u64)
                    .ok_or_else(|| DocsightError::ResourceLimit {
                        resource: "artifact source bytes".to_owned(),
                        limit: u64::MAX,
                    })?;
        }
        Ok(true)
    }

    fn read_exact_window<'a>(
        &'a self,
        offset: u64,
        buf: &'a mut [u8],
    ) -> Result<&'a [u8], DocsightError> {
        match self {
            Self::Bytes { bytes, .. } => {
                let start = usize::try_from(offset).map_err(|_| {
                    artifact_read_error(std::io::Error::other("offset exceeds usize"))
                })?;
                let end = start.checked_add(buf.len()).ok_or_else(|| {
                    artifact_read_error(std::io::Error::other("range exceeds usize"))
                })?;
                bytes
                    .get(start..end)
                    .ok_or_else(|| DocsightError::MalformedDocument {
                        message: "artifact source ended before declared length".to_owned(),
                    })
            }
            Self::Stream { source, .. } => {
                let mut filled = 0_usize;
                while filled < buf.len() {
                    let pos = offset.checked_add(filled as u64).ok_or_else(|| {
                        DocsightError::ResourceLimit {
                            resource: "artifact source bytes".to_owned(),
                            limit: u64::MAX,
                        }
                    })?;
                    match source.read_at(pos, &mut buf[filled..]) {
                        Ok(0) => {
                            return Err(DocsightError::MalformedDocument {
                                message: "artifact source ended before declared length".to_owned(),
                            });
                        }
                        Ok(read) => filled += read,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => return Err(artifact_read_error(error)),
                    }
                }
                Ok(&buf[..filled])
            }
        }
    }

    fn len(&self) -> u64 {
        match self {
            Self::Bytes { bytes, .. } => bytes.len() as u64,
            Self::Stream { len, .. } => *len,
        }
    }

    fn sha256(&self) -> &str {
        match self {
            Self::Bytes { sha256, .. } | Self::Stream { sha256, .. } => sha256,
        }
    }

    fn write_to<W: Write>(&self, writer: &mut W) -> Result<(), DocsightError> {
        match self {
            Self::Bytes { bytes, .. } => writer.write_all(bytes).map_err(artifact_write_error),
            Self::Stream { source, len, .. } => {
                let mut buf = [0_u8; DEFAULT_IO_WINDOW_BYTES];
                let mut offset = 0_u64;
                while offset < *len {
                    let take = usize::try_from((*len - offset).min(buf.len() as u64))
                        .map_err(|_| artifact_write_error("chunk size exceeds usize"))?;
                    match source.read_at(offset, &mut buf[..take]) {
                        Ok(0) => {
                            return Err(DocsightError::MalformedDocument {
                                message: "artifact source ended before declared length".to_owned(),
                            });
                        }
                        Ok(read) => {
                            writer
                                .write_all(&buf[..read])
                                .map_err(artifact_write_error)?;
                            offset = offset.checked_add(read as u64).ok_or_else(|| {
                                DocsightError::ResourceLimit {
                                    resource: "artifact source bytes".to_owned(),
                                    limit: u64::MAX,
                                }
                            })?;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => return Err(artifact_read_error(error)),
                    }
                }
                Ok(())
            }
        }
    }

    fn to_document_source(&self) -> Result<DocumentSource, DocsightError> {
        match self {
            Self::Bytes { bytes, .. } => DocumentSource::from_bytes(bytes.clone()),
            Self::Stream { source, .. } => DocumentSource::from_byte_source(Arc::clone(source)),
        }
    }
}

impl std::fmt::Debug for SourceData {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SourceData")
            .field("len", &self.len())
            .field("sha256", &self.sha256())
            .finish()
    }
}

impl PartialEq for SourceData {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.sha256() == other.sha256()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TraceArtifact {
    pub manifest: TraceManifest,
    source_data: SourceData,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ArtifactWriteResult {
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ReplayVerification {
    pub schema: &'static str,
    pub valid: bool,
    pub trace_sha256: String,
    pub document_sha256: String,
    pub display_list_sha256: String,
    pub raster_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofCrop {
    pub sha256: String,
    pub bytes: u64,
    pub media_type: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofBundleManifest {
    pub schema: String,
    pub trace: TraceManifest,
    pub evidence: Vec<EvidenceRecord>,
    pub crop: Option<ProofCrop>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProofBundle {
    pub manifest: ProofBundleManifest,
    source_data: SourceData,
    crop_png: Option<SourceData>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProofVerification {
    pub schema: &'static str,
    pub valid: bool,
    pub bundle_sha256: String,
    pub document_sha256: String,
    pub evidence_count: usize,
    pub trace_verified: bool,
    pub crop_verified: bool,
}

pub fn record_trace(
    source: &DocumentSource,
    request: &RenderRequest,
) -> Result<TraceArtifact, DocsightError> {
    record_trace_with_password(source, request, b"", ArtifactLimits::default())
}

pub fn record_trace_prepared(
    prepared: &PreparedDocument<'_>,
    request: &RenderRequest,
    limits: ArtifactLimits,
) -> Result<TraceArtifact, DocsightError> {
    let (manifest, _) = record_trace_prepared_manifest(prepared, request, limits, false)?;
    Ok(TraceArtifact {
        manifest,
        source_data: SourceData::from_document_source(prepared.source()),
    })
}

pub fn record_trace_with_password(
    source: &DocumentSource,
    request: &RenderRequest,
    password: &[u8],
    limits: ArtifactLimits,
) -> Result<TraceArtifact, DocsightError> {
    validate_document_size(source.size_bytes(), limits, "trace source bytes")?;
    let prepared = PreparedDocument::open_with_password(source, password)?;
    record_trace_prepared(&prepared, request, limits)
}

fn record_trace_prepared_manifest(
    prepared: &PreparedDocument<'_>,
    request: &RenderRequest,
    limits: ArtifactLimits,
    capture_crop: bool,
) -> Result<(TraceManifest, Option<SourceData>), DocsightError> {
    let source = prepared.source();
    validate_document_size(source.size_bytes(), limits, "trace source bytes")?;
    let (metadata, rendered_warnings, raster_sha256, raster_bytes, crop_data) = if capture_crop {
        let temp = anonymous_temp_file()?;
        let writer = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, TeeHashingWriter::new(temp));
        let (metadata, rendered_warnings, writer) =
            render_prepared_to_writer(prepared, request, writer)?;
        let tee = writer.into_inner().map_err(artifact_write_error)?;
        let (file, sha256, bytes) = tee.finish()?;
        let crop_data = SourceData::from_file(file, sha256.clone(), bytes);
        (metadata, rendered_warnings, sha256, bytes, Some(crop_data))
    } else {
        let (metadata, rendered_warnings, hasher) =
            render_prepared_to_writer(prepared, request, HashingWriter::new())?;
        let (sha256, bytes) = hasher.finish();
        (metadata, rendered_warnings, sha256, bytes, None)
    };
    let selector = TraceSelector::from_render_target(&request.target);
    let target = TraceTarget {
        selector,
        page: metadata.page,
        bbox: metadata.bbox,
        dpi: metadata.dpi,
    };
    let material = trace_material_prepared(prepared, metadata.page)?;
    let mut warnings = material.document().warnings.clone();
    for warning in &rendered_warnings {
        if !warnings.contains(warning) {
            warnings.push(warning.clone());
        }
    }
    let (glyph_runs, operations, decision_coverage) = material.trace_operations(metadata.page);
    let page_bbox = material.page_bbox(metadata.page)?;
    let mut display_list = TraceDisplayList {
        page: metadata.page,
        page_bbox,
        operations,
        sha256: String::new(),
    };
    display_list.sha256 = canonical_sha256(&display_list)?;
    let unavailable = decision_coverage.unavailable_names();
    if !unavailable.is_empty() {
        warnings.push(Diagnostic {
            code: "TRACE_DECISION_PARTIAL".to_owned(),
            severity: DiagnosticSeverity::Warning,
            message: format!(
                "trace does not expose complete decision data for {}",
                unavailable.join(", ")
            ),
            effect:
                "replay verifies the available normalized decisions and raster fingerprint only"
                    .to_owned(),
            object: None,
            page: Some(metadata.page),
            occurrences: None,
        });
    }
    let manifest = TraceManifest {
        schema: TRACE_SCHEMA.to_owned(),
        source: TraceSource {
            document_id: source.id(),
            document_sha256: source.sha256().to_owned(),
            format: source.format(),
            bytes: source.size_bytes(),
        },
        fingerprint: reproduction_fingerprint_prepared(prepared)?,
        target,
        decision_coverage,
        resources: trace_resources(&material, source)?,
        glyph_runs,
        table_sizing: material.trace_table_sizing(metadata.page),
        pagination: material.trace_pagination(metadata.page),
        display_list,
        raster: TraceRaster {
            page: metadata.page,
            dpi: metadata.dpi,
            bbox: metadata.bbox,
            width_px: metadata.width_px,
            height_px: metadata.height_px,
            media_type: metadata.media_type.to_owned(),
            sha256: raster_sha256,
            bytes: raster_bytes,
        },
        warnings,
    };
    Ok((manifest, crop_data))
}

pub fn create_proof_bundle(
    source: &DocumentSource,
    request: &RenderRequest,
    include_crop: bool,
) -> Result<ProofBundle, DocsightError> {
    create_proof_bundle_with_password(
        source,
        request,
        include_crop,
        b"",
        ArtifactLimits::default(),
    )
}

pub fn create_proof_bundle_prepared(
    prepared: &PreparedDocument<'_>,
    request: &RenderRequest,
    include_crop: bool,
    limits: ArtifactLimits,
) -> Result<ProofBundle, DocsightError> {
    let (manifest, crop_png) =
        build_proof_bundle_prepared_parts(prepared, request, include_crop, limits)?;
    Ok(ProofBundle {
        manifest,
        source_data: SourceData::from_document_source(prepared.source()),
        crop_png,
    })
}

pub fn create_proof_bundle_with_password(
    source: &DocumentSource,
    request: &RenderRequest,
    include_crop: bool,
    password: &[u8],
    limits: ArtifactLimits,
) -> Result<ProofBundle, DocsightError> {
    create_proof_bundle_with_password_and_budget(
        source,
        request,
        include_crop,
        password,
        limits,
        &docsight_core::ResourceBudget::default(),
    )
}

pub fn create_proof_bundle_with_password_and_budget(
    source: &DocumentSource,
    request: &RenderRequest,
    include_crop: bool,
    password: &[u8],
    limits: ArtifactLimits,
    budget: &docsight_core::ResourceBudget,
) -> Result<ProofBundle, DocsightError> {
    budget.validate()?;
    validate_document_size(source.size_bytes(), limits, "trace source bytes")?;
    let prepared = PreparedDocument::open_with_password_and_budget(source, password, budget)?;
    create_proof_bundle_prepared(&prepared, request, include_crop, limits)
}

fn build_proof_bundle_prepared_parts(
    prepared: &PreparedDocument<'_>,
    request: &RenderRequest,
    include_crop: bool,
    limits: ArtifactLimits,
) -> Result<(ProofBundleManifest, Option<SourceData>), DocsightError> {
    let (trace_manifest, captured_crop) =
        record_trace_prepared_manifest(prepared, request, limits, include_crop)?;
    let document = prepared.document()?;
    let glyph_coverage = glyph_coverage_prepared(prepared)?;
    let evidence = selected_evidence(
        document,
        prepared.source(),
        &trace_manifest.target,
        trace_manifest.raster.sha256.clone(),
        glyph_coverage,
    )?;
    let (crop_png, crop) = if include_crop {
        let crop_data = captured_crop.ok_or_else(|| DocsightError::BackendFailure {
            backend: "proof bundle".to_owned(),
            message: "expected captured crop artifact".to_owned(),
        })?;
        let crop = ProofCrop {
            sha256: trace_manifest.raster.sha256.clone(),
            bytes: trace_manifest.raster.bytes,
            media_type: "image/png".to_owned(),
        };
        (Some(crop_data), Some(crop))
    } else {
        (None, None)
    };
    Ok((
        ProofBundleManifest {
            schema: PROOF_BUNDLE_SCHEMA.to_owned(),
            trace: trace_manifest,
            evidence,
            crop,
        },
        crop_png,
    ))
}

pub fn read_trace(path: &Path) -> Result<TraceArtifact, DocsightError> {
    read_trace_with_limits(path, ArtifactLimits::default())
}

pub fn read_trace_with_limits(
    path: &Path,
    limits: ArtifactLimits,
) -> Result<TraceArtifact, DocsightError> {
    let (file, file_len) = open_bounded_archive_file(path, None, "trace artifact")?;
    let file_arc = Arc::new(file);
    let mut archive = ZipArchive::new(BufReader::new(Arc::clone(&file_arc))).map_err(|error| {
        DocsightError::MalformedDocument {
            message: format!("artifact ZIP is invalid: {error}"),
        }
    })?;
    if archive.len() != 2 {
        return Err(DocsightError::MalformedDocument {
            message: "artifact entry count is invalid".to_owned(),
        });
    }
    let manifest_bytes = read_zip_entry_bounded(&mut archive, 0, "manifest.json", None)?;
    let manifest: TraceManifest = deserialize_manifest(&manifest_bytes, "trace")?;
    validate_trace_manifest(&manifest)?;
    let source_meta = inspect_zip_entry(&mut archive, 1, "source.bin", limits.max_document_bytes)?;
    let expected_len = canonical_stored_zip_len(&[
        ("manifest.json", manifest_bytes.len() as u64),
        ("source.bin", source_meta.size),
    ])?;
    if file_len != expected_len {
        return Err(DocsightError::VerificationFailed {
            message: "trace archive is not canonical".to_owned(),
        });
    }
    if source_meta.size != manifest.source.bytes {
        return Err(DocsightError::VerificationFailed {
            message: "trace source length disagrees with manifest".to_owned(),
        });
    }
    let file_source: Arc<dyn ByteSource> = Arc::new(FileByteSource::from_shared_file(
        file_arc,
        file_len,
        Some(path.to_path_buf()),
    ));
    let slice: Arc<dyn ByteSource> = Arc::new(
        SliceSource::new(file_source, source_meta.data_start, source_meta.size).map_err(|_| {
            DocsightError::MalformedDocument {
                message: "trace source entry extends beyond archive".to_owned(),
            }
        })?,
    );
    let source_sha256 = slice.stream_sha256_hex().map_err(artifact_read_error)?;
    if source_sha256 != manifest.source.document_sha256 {
        return Err(DocsightError::VerificationFailed {
            message: "trace source SHA-256 disagrees with manifest".to_owned(),
        });
    }
    let artifact = TraceArtifact {
        manifest,
        source_data: SourceData::Stream {
            source: slice,
            sha256: source_sha256,
            len: source_meta.size,
        },
    };
    let manifest_canonical = canonical_json(&artifact.manifest)?;
    if manifest_canonical != manifest_bytes {
        return Err(DocsightError::VerificationFailed {
            message: "trace archive is not canonical".to_owned(),
        });
    }
    Ok(artifact)
}

pub fn read_proof_bundle(path: &Path) -> Result<ProofBundle, DocsightError> {
    read_proof_bundle_with_limits(path, ArtifactLimits::default())
}

pub fn read_proof_bundle_with_limits(
    path: &Path,
    limits: ArtifactLimits,
) -> Result<ProofBundle, DocsightError> {
    let (file, file_len) = open_bounded_archive_file(path, None, "proof bundle")?;
    let file_arc = Arc::new(file);
    let mut archive = ZipArchive::new(BufReader::new(Arc::clone(&file_arc))).map_err(|error| {
        DocsightError::MalformedDocument {
            message: format!("artifact ZIP is invalid: {error}"),
        }
    })?;
    let entry_count = archive.len();
    if entry_count != 2 && entry_count != 3 {
        return Err(DocsightError::MalformedDocument {
            message: "proof bundle must contain manifest.json, source.bin and optional crop.png"
                .to_owned(),
        });
    }
    let manifest_bytes = read_zip_entry_bounded(&mut archive, 0, "manifest.json", None)?;
    let manifest: ProofBundleManifest = deserialize_manifest(&manifest_bytes, "proof bundle")?;
    validate_proof_manifest(&manifest)?;
    let source_meta = inspect_zip_entry(&mut archive, 1, "source.bin", limits.max_document_bytes)?;
    let crop_meta = if entry_count == 3 {
        Some(inspect_zip_entry(&mut archive, 2, "crop.png", None)?)
    } else {
        None
    };
    if manifest.crop.is_some() != crop_meta.is_some() {
        return Err(DocsightError::MalformedDocument {
            message: "proof crop manifest and artifact entry disagree".to_owned(),
        });
    }
    let mut expected_entries = vec![
        ("manifest.json", manifest_bytes.len() as u64),
        ("source.bin", source_meta.size),
    ];
    if let Some(meta) = &crop_meta {
        expected_entries.push(("crop.png", meta.size));
    }
    let expected_len = canonical_stored_zip_len(&expected_entries)?;
    if file_len != expected_len {
        return Err(DocsightError::VerificationFailed {
            message: "proof bundle archive is not canonical".to_owned(),
        });
    }
    if source_meta.size != manifest.trace.source.bytes {
        return Err(DocsightError::VerificationFailed {
            message: "proof source length disagrees with manifest".to_owned(),
        });
    }
    let file_source: Arc<dyn ByteSource> = Arc::new(FileByteSource::from_shared_file(
        file_arc,
        file_len,
        Some(path.to_path_buf()),
    ));
    let slice: Arc<dyn ByteSource> = Arc::new(
        SliceSource::new(
            Arc::clone(&file_source),
            source_meta.data_start,
            source_meta.size,
        )
        .map_err(|_| DocsightError::MalformedDocument {
            message: "proof source entry extends beyond archive".to_owned(),
        })?,
    );
    let source_sha256 = slice.stream_sha256_hex().map_err(artifact_read_error)?;
    if source_sha256 != manifest.trace.source.document_sha256 {
        return Err(DocsightError::VerificationFailed {
            message: "proof source SHA-256 disagrees with manifest".to_owned(),
        });
    }
    let crop_png = if let Some(meta) = crop_meta {
        let crop_slice: Arc<dyn ByteSource> = Arc::new(
            SliceSource::new(file_source, meta.data_start, meta.size).map_err(|_| {
                DocsightError::MalformedDocument {
                    message: "proof crop entry extends beyond archive".to_owned(),
                }
            })?,
        );
        let crop_sha256 = crop_slice
            .stream_sha256_hex()
            .map_err(artifact_read_error)?;
        if let Some(declared) = &manifest.crop
            && (declared.bytes != meta.size || declared.sha256 != crop_sha256)
        {
            return Err(DocsightError::VerificationFailed {
                message: "proof crop disagrees with manifest".to_owned(),
            });
        }
        Some(SourceData::Stream {
            source: crop_slice,
            sha256: crop_sha256,
            len: meta.size,
        })
    } else {
        None
    };
    let bundle = ProofBundle {
        manifest,
        source_data: SourceData::Stream {
            source: slice,
            sha256: source_sha256,
            len: source_meta.size,
        },
        crop_png,
    };
    if canonical_json(&bundle.manifest)? != manifest_bytes {
        return Err(DocsightError::VerificationFailed {
            message: "proof bundle archive is not canonical".to_owned(),
        });
    }
    Ok(bundle)
}

pub fn verify_trace(trace: &TraceArtifact) -> Result<ReplayVerification, DocsightError> {
    verify_trace_with_password(trace, b"", ArtifactLimits::default())
}

pub fn verify_trace_prepared(
    trace: &TraceArtifact,
    prepared: &PreparedDocument<'_>,
    limits: ArtifactLimits,
) -> Result<ReplayVerification, DocsightError> {
    validate_trace_manifest(&trace.manifest)?;
    if prepared.source().sha256() != trace.manifest.source.document_sha256 {
        return Err(DocsightError::VerificationFailed {
            message: "prepared document does not match trace source digest".to_owned(),
        });
    }
    let (reproduced_manifest, _) = record_trace_prepared_manifest(
        prepared,
        &trace.manifest.target.to_request(),
        limits,
        false,
    )?;
    if trace.manifest != reproduced_manifest {
        return Err(DocsightError::VerificationFailed {
            message: "trace manifest differs from deterministic replay".to_owned(),
        });
    }
    let manifest_bytes = trace.prepare_archive(limits)?;
    let trace_sha256 = digest_archive_streaming(&[
        ArchiveEntry::Bytes("manifest.json", &manifest_bytes),
        ArchiveEntry::Source("source.bin", &trace.source_data),
    ])?;
    Ok(ReplayVerification {
        schema: TRACE_SCHEMA,
        valid: true,
        trace_sha256,
        document_sha256: trace.manifest.source.document_sha256.clone(),
        display_list_sha256: trace.manifest.display_list.sha256.clone(),
        raster_sha256: trace.manifest.raster.sha256.clone(),
    })
}

pub fn verify_trace_with_password(
    trace: &TraceArtifact,
    password: &[u8],
    limits: ArtifactLimits,
) -> Result<ReplayVerification, DocsightError> {
    validate_trace_manifest(&trace.manifest)?;
    let source = trace.source_data.to_document_source()?;
    let prepared = PreparedDocument::open_with_password(&source, password)?;
    verify_trace_prepared(trace, &prepared, limits)
}

pub fn verify_proof_bundle(bundle: &ProofBundle) -> Result<ProofVerification, DocsightError> {
    verify_proof_bundle_with_password(bundle, b"", ArtifactLimits::default())
}

pub fn verify_proof_bundle_prepared(
    bundle: &ProofBundle,
    prepared: &PreparedDocument<'_>,
    limits: ArtifactLimits,
) -> Result<ProofVerification, DocsightError> {
    validate_proof_manifest(&bundle.manifest)?;
    if prepared.source().sha256() != bundle.manifest.trace.source.document_sha256 {
        return Err(DocsightError::VerificationFailed {
            message: "prepared document does not match proof bundle source digest".to_owned(),
        });
    }
    let (reproduced_manifest, reproduced_crop) = build_proof_bundle_prepared_parts(
        prepared,
        &bundle.manifest.trace.target.to_request(),
        bundle.crop_png.is_some(),
        limits,
    )?;
    if bundle.manifest != reproduced_manifest {
        return Err(DocsightError::VerificationFailed {
            message: "proof bundle manifest differs from deterministic verification".to_owned(),
        });
    }
    let crops_match = match (&bundle.crop_png, &reproduced_crop) {
        (Some(left), Some(right)) => left.stream_equals(right)?,
        (None, None) => true,
        _ => false,
    };
    if !crops_match {
        return Err(DocsightError::VerificationFailed {
            message: "proof bundle crop differs from deterministic verification".to_owned(),
        });
    }
    let manifest_bytes = bundle.prepare_archive(limits)?;
    let mut entries = vec![
        ArchiveEntry::Bytes("manifest.json", &manifest_bytes),
        ArchiveEntry::Source("source.bin", &bundle.source_data),
    ];
    if let Some(crop) = &bundle.crop_png {
        entries.push(ArchiveEntry::Source("crop.png", crop));
    }
    let bundle_sha256 = digest_archive_streaming(&entries)?;
    Ok(ProofVerification {
        schema: PROOF_BUNDLE_SCHEMA,
        valid: true,
        bundle_sha256,
        document_sha256: bundle.manifest.trace.source.document_sha256.clone(),
        evidence_count: bundle.manifest.evidence.len(),
        trace_verified: true,
        crop_verified: bundle.crop_png.is_some(),
    })
}

pub fn verify_proof_bundle_with_password(
    bundle: &ProofBundle,
    password: &[u8],
    limits: ArtifactLimits,
) -> Result<ProofVerification, DocsightError> {
    verify_proof_bundle_with_password_and_budget(
        bundle,
        password,
        limits,
        &docsight_core::ResourceBudget::default(),
    )
}

pub fn verify_proof_bundle_with_password_and_budget(
    bundle: &ProofBundle,
    password: &[u8],
    limits: ArtifactLimits,
    budget: &docsight_core::ResourceBudget,
) -> Result<ProofVerification, DocsightError> {
    budget.validate()?;
    validate_proof_manifest(&bundle.manifest)?;
    let source = bundle.source_data.to_document_source()?;
    let prepared = PreparedDocument::open_with_password_and_budget(&source, password, budget)?;
    verify_proof_bundle_prepared(bundle, &prepared, limits)
}

impl TraceArtifact {
    pub fn document_source(&self) -> Result<DocumentSource, DocsightError> {
        self.source_data.to_document_source()
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, DocsightError> {
        self.to_bytes_with_limits(ArtifactLimits::default())
    }

    pub fn to_bytes_with_limits(&self, limits: ArtifactLimits) -> Result<Vec<u8>, DocsightError> {
        let manifest = self.prepare_archive(limits)?;
        let cursor = encode_archive_stream(
            Cursor::new(Vec::new()),
            &[
                ArchiveEntry::Bytes("manifest.json", &manifest),
                ArchiveEntry::Source("source.bin", &self.source_data),
            ],
        )?;
        Ok(cursor.into_inner())
    }

    fn prepare_archive(&self, limits: ArtifactLimits) -> Result<Vec<u8>, DocsightError> {
        validate_trace_manifest(&self.manifest)?;
        let source_bytes = self.source_data.len();
        validate_document_size(source_bytes, limits, "trace source bytes")?;
        canonical_json(&self.manifest)
    }

    pub fn write(&self, path: &Path) -> Result<ArtifactWriteResult, DocsightError> {
        self.write_with_limits(path, ArtifactLimits::default())
    }

    pub fn write_with_limits(
        &self,
        path: &Path,
        limits: ArtifactLimits,
    ) -> Result<ArtifactWriteResult, DocsightError> {
        let manifest = self.prepare_archive(limits)?;
        write_archive_streaming(
            path,
            None,
            "trace artifact bytes",
            &[
                ArchiveEntry::Bytes("manifest.json", &manifest),
                ArchiveEntry::Source("source.bin", &self.source_data),
            ],
        )
    }

    pub fn write_to_file_with_limits(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        limits: ArtifactLimits,
    ) -> Result<ArtifactWriteResult, DocsightError> {
        let manifest = self.prepare_archive(limits)?;
        write_archive_to_file(
            file,
            path,
            None,
            "trace artifact bytes",
            &[
                ArchiveEntry::Bytes("manifest.json", &manifest),
                ArchiveEntry::Source("source.bin", &self.source_data),
            ],
        )
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DocsightError> {
        Self::from_bytes_with_limits(bytes, ArtifactLimits::default())
    }

    pub fn from_bytes_with_limits(
        bytes: &[u8],
        limits: ArtifactLimits,
    ) -> Result<Self, DocsightError> {
        let mut entries = decode_archive(bytes, &["manifest.json", "source.bin"])?;
        let source_vec = entries
            .pop()
            .ok_or_else(|| DocsightError::MalformedDocument {
                message: "artifact entry count is invalid".to_owned(),
            })?;
        let manifest_vec = entries
            .pop()
            .ok_or_else(|| DocsightError::MalformedDocument {
                message: "artifact entry count is invalid".to_owned(),
            })?;
        validate_document_size(source_vec.len() as u64, limits, "trace source bytes")?;
        let manifest: TraceManifest = deserialize_manifest(&manifest_vec, "trace")?;
        let artifact = Self {
            manifest,
            source_data: SourceData::from_bytes(source_vec),
        };
        let manifest_bytes = artifact.prepare_archive(limits)?;
        if !archive_matches_bytes_streaming(
            &[
                ArchiveEntry::Bytes("manifest.json", &manifest_bytes),
                ArchiveEntry::Source("source.bin", &artifact.source_data),
            ],
            bytes,
        )? {
            return Err(DocsightError::VerificationFailed {
                message: "trace archive is not canonical".to_owned(),
            });
        }
        Ok(artifact)
    }
}

impl ProofBundle {
    pub fn document_source(&self) -> Result<DocumentSource, DocsightError> {
        self.source_data.to_document_source()
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, DocsightError> {
        self.to_bytes_with_limits(ArtifactLimits::default())
    }

    fn prepare_archive(&self, limits: ArtifactLimits) -> Result<Vec<u8>, DocsightError> {
        validate_proof_manifest(&self.manifest)?;
        let source_bytes = self.source_data.len();
        validate_document_size(source_bytes, limits, "proof source bytes")?;
        canonical_json(&self.manifest)
    }

    pub fn to_bytes_with_limits(&self, limits: ArtifactLimits) -> Result<Vec<u8>, DocsightError> {
        let manifest = self.prepare_archive(limits)?;
        let mut entries = vec![
            ArchiveEntry::Bytes("manifest.json", &manifest),
            ArchiveEntry::Source("source.bin", &self.source_data),
        ];
        if let Some(crop) = &self.crop_png {
            entries.push(ArchiveEntry::Source("crop.png", crop));
        }
        let cursor = encode_archive_stream(Cursor::new(Vec::new()), &entries)?;
        Ok(cursor.into_inner())
    }

    pub fn write(&self, path: &Path) -> Result<ArtifactWriteResult, DocsightError> {
        self.write_with_limits(path, ArtifactLimits::default())
    }

    pub fn write_with_limits(
        &self,
        path: &Path,
        limits: ArtifactLimits,
    ) -> Result<ArtifactWriteResult, DocsightError> {
        let manifest = self.prepare_archive(limits)?;
        let mut entries = vec![
            ArchiveEntry::Bytes("manifest.json", &manifest),
            ArchiveEntry::Source("source.bin", &self.source_data),
        ];
        if let Some(crop) = &self.crop_png {
            entries.push(ArchiveEntry::Source("crop.png", crop));
        }
        write_archive_streaming(path, None, "proof bundle bytes", &entries)
    }

    pub fn write_to_file_with_limits(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        limits: ArtifactLimits,
    ) -> Result<ArtifactWriteResult, DocsightError> {
        let manifest = self.prepare_archive(limits)?;
        let mut entries = vec![
            ArchiveEntry::Bytes("manifest.json", &manifest),
            ArchiveEntry::Source("source.bin", &self.source_data),
        ];
        if let Some(crop) = &self.crop_png {
            entries.push(ArchiveEntry::Source("crop.png", crop));
        }
        write_archive_to_file(file, path, None, "proof bundle bytes", &entries)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DocsightError> {
        Self::from_bytes_with_limits(bytes, ArtifactLimits::default())
    }

    pub fn from_bytes_with_limits(
        bytes: &[u8],
        limits: ArtifactLimits,
    ) -> Result<Self, DocsightError> {
        let entries = decode_archive_flexible(bytes)?;
        if entries.len() != 2 && entries.len() != 3 {
            return Err(DocsightError::MalformedDocument {
                message:
                    "proof bundle must contain manifest.json, source.bin and optional crop.png"
                        .to_owned(),
            });
        }
        let expected = if entries.len() == 3 {
            ["manifest.json", "source.bin", "crop.png"].as_slice()
        } else {
            ["manifest.json", "source.bin"].as_slice()
        };
        for (entry, expected_name) in entries.iter().zip(expected) {
            if entry.0 != *expected_name {
                return Err(DocsightError::MalformedDocument {
                    message: "proof bundle entries are not canonical".to_owned(),
                });
            }
        }
        validate_document_size(entries[1].1.len() as u64, limits, "proof source bytes")?;
        let manifest: ProofBundleManifest = deserialize_manifest(&entries[0].1, "proof bundle")?;
        let crop_png = if entries.len() == 3 {
            Some(SourceData::from_bytes(entries[2].1.clone()))
        } else {
            None
        };
        let bundle = Self {
            manifest,
            source_data: SourceData::from_bytes(entries[1].1.clone()),
            crop_png,
        };
        if bundle.manifest.crop.is_some() != bundle.crop_png.is_some() {
            return Err(DocsightError::MalformedDocument {
                message: "proof crop manifest and artifact entry disagree".to_owned(),
            });
        }
        let manifest_bytes = bundle.prepare_archive(limits)?;
        let mut archive_entries = vec![
            ArchiveEntry::Bytes("manifest.json", &manifest_bytes),
            ArchiveEntry::Source("source.bin", &bundle.source_data),
        ];
        if let Some(crop) = &bundle.crop_png {
            archive_entries.push(ArchiveEntry::Source("crop.png", crop));
        }
        if !archive_matches_bytes_streaming(&archive_entries, bytes)? {
            return Err(DocsightError::VerificationFailed {
                message: "proof bundle archive is not canonical".to_owned(),
            });
        }
        Ok(bundle)
    }
}

enum TraceMaterial<'a> {
    Docx {
        document: &'a Document,
        pages: &'a [LaidOutPage],
    },
    Pdf {
        document: &'a Document,
        page: PdfTracePage,
    },
}

impl<'a> TraceMaterial<'a> {
    fn document(&self) -> &Document {
        match self {
            Self::Docx { document, .. } | Self::Pdf { document, .. } => document,
        }
    }

    fn page_bbox(&self, page_number: u32) -> Result<Rect, DocsightError> {
        let page =
            self.document()
                .page(page_number)
                .ok_or_else(|| DocsightError::ObjectNotFound {
                    object: format!("page {page_number}"),
                })?;
        Rect::new(0.0, 0.0, page.width_pt, page.height_pt)
    }

    fn trace_operations(
        &self,
        target_page: u32,
    ) -> (
        Vec<TraceGlyphRun>,
        Vec<TraceDisplayOperation>,
        TraceDecisionCoverage,
    ) {
        match self {
            Self::Docx { pages, .. } => {
                let mut glyph_runs = Vec::new();
                let mut operations = Vec::new();
                for page in pages.iter().filter(|page| page.number == target_page) {
                    for (rect, color_argb) in page
                        .fills
                        .iter()
                        .map(|fill| (fill.rect, fill.color_argb))
                        .chain(
                            page.runs
                                .iter()
                                .filter_map(|run| run.underline.map(|rect| (rect, run.color_argb))),
                        )
                    {
                        let point = |x, y| docsight_pdf::PdfTracePoint { x, y };
                        operations.push(TraceDisplayOperation::Fill {
                            path: vec![
                                PdfTracePathSegment::Move {
                                    point: point(rect.x0, rect.y0),
                                },
                                PdfTracePathSegment::Line {
                                    point: point(rect.x1, rect.y0),
                                },
                                PdfTracePathSegment::Line {
                                    point: point(rect.x1, rect.y1),
                                },
                                PdfTracePathSegment::Line {
                                    point: point(rect.x0, rect.y1),
                                },
                                PdfTracePathSegment::Close,
                            ],
                            color_argb,
                            fill_rule: PdfTraceFillRule::Nonzero,
                            clips: Vec::new(),
                        });
                    }
                    for border in &page.borders {
                        operations.push(TraceDisplayOperation::Border {
                            bbox: border.rect,
                            color_argb: border.color_argb,
                        });
                    }
                    for shape in &page.shapes {
                        let path = shape_trace_path(shape);
                        if let Some(color_argb) = shape.fill_argb
                            && shape.kind != ShapeGeometryKind::Line
                        {
                            operations.push(TraceDisplayOperation::Fill {
                                path: path.clone(),
                                color_argb,
                                fill_rule: PdfTraceFillRule::Nonzero,
                                clips: Vec::new(),
                            });
                        }
                        if let Some(color_argb) = shape.stroke_argb
                            && shape.stroke_width_pt > 0.0
                        {
                            operations.push(TraceDisplayOperation::Stroke {
                                path,
                                color_argb,
                                width_pt: shape.stroke_width_pt,
                                line_cap: PdfTraceLineCap::Butt,
                                line_join: PdfTraceLineJoin::Miter,
                                miter_limit: 10.0,
                                dash_pattern_pt: Vec::new(),
                                dash_phase_pt: 0.0,
                                clips: Vec::new(),
                            });
                        }
                    }
                    for run in &page.runs {
                        let text_sha256 = sha256_hex(run.text.as_bytes());
                        glyph_runs.push(TraceGlyphRun {
                            text_sha256: text_sha256.clone(),
                            bbox: run.bbox,
                            font_size_pt: run.font_size,
                            font_name: format!(
                                "{};bold={};italic={}",
                                run.font_family, run.bold, run.italic
                            ),
                            bold: run.bold,
                            color_argb: run.color_argb,
                        });
                        operations.push(TraceDisplayOperation::Text {
                            text_sha256,
                            bbox: run.bbox,
                            font_size_pt: run.font_size,
                            font_name: format!(
                                "{};bold={};italic={}",
                                run.font_family, run.bold, run.italic
                            ),
                            bold: run.bold,
                            color_argb: run.color_argb,
                            stroke_color_argb: run.color_argb,
                            stroke_width_pt: 1.0,
                            render_mode: 0,
                            mirrored_x: false,
                            clips: Vec::new(),
                        });
                    }
                }
                (
                    glyph_runs,
                    operations,
                    TraceDecisionCoverage {
                        resolved_resources: TraceDecisionStatus::Verified,
                        glyph_metrics: TraceDecisionStatus::Verified,
                        line_breaks: TraceDecisionStatus::Verified,
                        table_sizing: TraceDecisionStatus::Verified,
                        pagination: TraceDecisionStatus::Verified,
                        display_list_operations: TraceDecisionStatus::Verified,
                    },
                )
            }
            Self::Pdf { page, .. } => {
                let glyph_runs = page
                    .spans
                    .iter()
                    .map(|span| TraceGlyphRun {
                        text_sha256: sha256_hex(span.text.as_bytes()),
                        bbox: span.bbox,
                        font_size_pt: span.font_size_pt,
                        font_name: span.font_name.clone(),
                        bold: span.bold,
                        color_argb: span.argb,
                    })
                    .collect::<Vec<_>>();
                let operations = page.operations.iter().map(trace_pdf_operation).collect();
                (
                    glyph_runs,
                    operations,
                    TraceDecisionCoverage {
                        resolved_resources: TraceDecisionStatus::Verified,
                        glyph_metrics: TraceDecisionStatus::Verified,
                        line_breaks: TraceDecisionStatus::NotApplicable,
                        table_sizing: TraceDecisionStatus::NotApplicable,
                        pagination: TraceDecisionStatus::NotApplicable,
                        display_list_operations: TraceDecisionStatus::Verified,
                    },
                )
            }
        }
    }

    fn trace_table_sizing(&self, page: u32) -> Vec<TraceTableSizing> {
        match self {
            Self::Docx { document, .. } => trace_tables(document, page),
            Self::Pdf { .. } => Vec::new(),
        }
    }

    fn trace_pagination(&self, page: u32) -> Vec<TracePaginationDecision> {
        match self {
            Self::Docx { document, .. } => trace_pagination(document, page),
            Self::Pdf { .. } => Vec::new(),
        }
    }
}

fn shape_trace_path(shape: &ShapeLayout) -> Vec<PdfTracePathSegment> {
    let pt = |x, y| docsight_pdf::PdfTracePoint { x, y };
    const KAPPA: f32 = 0.552_284_8;
    match shape.kind {
        ShapeGeometryKind::Line => {
            let (x0, y0, x1, y1) = shape.line_points.unwrap_or((
                shape.rect.x0,
                shape.rect.y0,
                shape.rect.x1,
                shape.rect.y1,
            ));
            vec![
                PdfTracePathSegment::Move { point: pt(x0, y0) },
                PdfTracePathSegment::Line { point: pt(x1, y1) },
            ]
        }
        ShapeGeometryKind::Rect => vec![
            PdfTracePathSegment::Move {
                point: pt(shape.rect.x0, shape.rect.y0),
            },
            PdfTracePathSegment::Line {
                point: pt(shape.rect.x1, shape.rect.y0),
            },
            PdfTracePathSegment::Line {
                point: pt(shape.rect.x1, shape.rect.y1),
            },
            PdfTracePathSegment::Line {
                point: pt(shape.rect.x0, shape.rect.y1),
            },
            PdfTracePathSegment::Close,
        ],
        ShapeGeometryKind::RoundRect => {
            let r = shape.corner_radius_pt.clamp(
                0.0,
                (shape.rect.width() * 0.5).min(shape.rect.height() * 0.5),
            );
            if r <= 0.001 {
                return vec![
                    PdfTracePathSegment::Move {
                        point: pt(shape.rect.x0, shape.rect.y0),
                    },
                    PdfTracePathSegment::Line {
                        point: pt(shape.rect.x1, shape.rect.y0),
                    },
                    PdfTracePathSegment::Line {
                        point: pt(shape.rect.x1, shape.rect.y1),
                    },
                    PdfTracePathSegment::Line {
                        point: pt(shape.rect.x0, shape.rect.y1),
                    },
                    PdfTracePathSegment::Close,
                ];
            }
            let c = r * KAPPA;
            let (x0, y0, x1, y1) = (shape.rect.x0, shape.rect.y0, shape.rect.x1, shape.rect.y1);
            vec![
                PdfTracePathSegment::Move {
                    point: pt(x0 + r, y0),
                },
                PdfTracePathSegment::Line {
                    point: pt(x1 - r, y0),
                },
                PdfTracePathSegment::Cubic {
                    control_1: pt(x1 - r + c, y0),
                    control_2: pt(x1, y0 + r - c),
                    end: pt(x1, y0 + r),
                },
                PdfTracePathSegment::Line {
                    point: pt(x1, y1 - r),
                },
                PdfTracePathSegment::Cubic {
                    control_1: pt(x1, y1 - r + c),
                    control_2: pt(x1 - r + c, y1),
                    end: pt(x1 - r, y1),
                },
                PdfTracePathSegment::Line {
                    point: pt(x0 + r, y1),
                },
                PdfTracePathSegment::Cubic {
                    control_1: pt(x0 + r - c, y1),
                    control_2: pt(x0, y1 - r + c),
                    end: pt(x0, y1 - r),
                },
                PdfTracePathSegment::Line {
                    point: pt(x0, y0 + r),
                },
                PdfTracePathSegment::Cubic {
                    control_1: pt(x0, y0 + r - c),
                    control_2: pt(x0 + r - c, y0),
                    end: pt(x0 + r, y0),
                },
                PdfTracePathSegment::Close,
            ]
        }
        ShapeGeometryKind::Ellipse => {
            let rx = shape.rect.width() * 0.5;
            let ry = shape.rect.height() * 0.5;
            let cx = shape.rect.x0 + rx;
            let cy = shape.rect.y0 + ry;
            let kx = rx * KAPPA;
            let ky = ry * KAPPA;
            vec![
                PdfTracePathSegment::Move {
                    point: pt(cx + rx, cy),
                },
                PdfTracePathSegment::Cubic {
                    control_1: pt(cx + rx, cy + ky),
                    control_2: pt(cx + kx, cy + ry),
                    end: pt(cx, cy + ry),
                },
                PdfTracePathSegment::Cubic {
                    control_1: pt(cx - kx, cy + ry),
                    control_2: pt(cx - rx, cy + ky),
                    end: pt(cx - rx, cy),
                },
                PdfTracePathSegment::Cubic {
                    control_1: pt(cx - rx, cy - ky),
                    control_2: pt(cx - kx, cy - ry),
                    end: pt(cx, cy - ry),
                },
                PdfTracePathSegment::Cubic {
                    control_1: pt(cx + kx, cy - ry),
                    control_2: pt(cx + rx, cy - ky),
                    end: pt(cx + rx, cy),
                },
                PdfTracePathSegment::Close,
            ]
        }
    }
}

fn trace_pdf_operation(operation: &PdfTraceDisplayOperation) -> TraceDisplayOperation {
    match operation {
        PdfTraceDisplayOperation::Text {
            text,
            bbox,
            font_size_pt,
            font_name,
            bold,
            color_argb,
            stroke_color_argb,
            stroke_width_pt,
            render_mode,
            mirrored_x,
            clips,
        } => TraceDisplayOperation::Text {
            text_sha256: sha256_hex(text.as_bytes()),
            bbox: *bbox,
            font_size_pt: *font_size_pt,
            font_name: font_name.clone(),
            bold: *bold,
            color_argb: *color_argb,
            stroke_color_argb: *stroke_color_argb,
            stroke_width_pt: *stroke_width_pt,
            render_mode: *render_mode,
            mirrored_x: *mirrored_x,
            clips: clips.clone(),
        },
        PdfTraceDisplayOperation::Fill {
            path,
            color_argb,
            fill_rule,
            clips,
        } => TraceDisplayOperation::Fill {
            path: path.clone(),
            color_argb: *color_argb,
            fill_rule: *fill_rule,
            clips: clips.clone(),
        },
        PdfTraceDisplayOperation::Stroke {
            path,
            color_argb,
            width_pt,
            line_cap,
            line_join,
            miter_limit,
            dash_pattern_pt,
            dash_phase_pt,
            clips,
        } => TraceDisplayOperation::Stroke {
            path: path.clone(),
            color_argb: *color_argb,
            width_pt: *width_pt,
            line_cap: *line_cap,
            line_join: *line_join,
            miter_limit: *miter_limit,
            dash_pattern_pt: dash_pattern_pt.clone(),
            dash_phase_pt: *dash_phase_pt,
            clips: clips.clone(),
        },
        PdfTraceDisplayOperation::Figure {
            bbox,
            resource_name,
            clips,
        } => TraceDisplayOperation::Figure {
            bbox: *bbox,
            resource_name: resource_name.clone(),
            clips: clips.clone(),
        },
    }
}

fn trace_material_prepared<'a>(
    prepared: &'a PreparedDocument<'_>,
    page: u32,
) -> Result<TraceMaterial<'a>, DocsightError> {
    if let Some(docx) = prepared.docx() {
        let laid_out = docx.laid_out();
        return Ok(TraceMaterial::Docx {
            document: &laid_out.document,
            pages: &laid_out.pages,
        });
    }
    let pdf = prepared
        .pdf()
        .ok_or_else(|| DocsightError::BackendFailure {
            backend: "docsight-render".to_owned(),
            message: "prepared document has neither DOCX nor PDF backing".to_owned(),
        })?;
    let document = prepared.document()?;
    let page = pdf.trace_page(page)?;
    Ok(TraceMaterial::Pdf { document, page })
}

fn trace_resources(
    material: &TraceMaterial<'_>,
    source: &DocumentSource,
) -> Result<Vec<TraceResource>, DocsightError> {
    match material {
        TraceMaterial::Docx { document, .. } => Ok(document
            .resources
            .iter()
            .map(|resource| TraceResource {
                id: resource.id.to_string(),
                kind: resource.kind.into(),
                name: resource.name.clone(),
                target: resource.target.clone(),
                content_sha256: resource.content_sha256.clone(),
            })
            .collect()),
        TraceMaterial::Pdf { page, .. } => page
            .resources
            .iter()
            .map(|resource| {
                let kind = match resource.kind {
                    PdfTraceResourceKind::Font => TraceResourceKind::Font,
                    PdfTraceResourceKind::GraphicsState => TraceResourceKind::GraphicsState,
                    PdfTraceResourceKind::XObject => TraceResourceKind::XObject,
                };
                let path = format!(
                    "pdf::resource::{}::{}",
                    trace_resource_kind_name(kind),
                    resource.name
                );
                Ok(TraceResource {
                    id: ObjectId::new("res", source.sha256(), &path)?.to_string(),
                    kind,
                    name: resource.name.clone(),
                    target: resource.target.clone(),
                    content_sha256: resource.content_sha256.clone(),
                })
            })
            .collect(),
    }
}

fn trace_resource_kind_name(kind: TraceResourceKind) -> &'static str {
    match kind {
        TraceResourceKind::Font => "font",
        TraceResourceKind::Image => "image",
        TraceResourceKind::Relationship => "relationship",
        TraceResourceKind::EmbeddedObject => "embedded_object",
        TraceResourceKind::GraphicsState => "graphics_state",
        TraceResourceKind::XObject => "x_object",
    }
}

impl From<ResourceKind> for TraceResourceKind {
    fn from(value: ResourceKind) -> Self {
        match value {
            ResourceKind::Font => Self::Font,
            ResourceKind::Image => Self::Image,
            ResourceKind::Relationship => Self::Relationship,
            ResourceKind::EmbeddedObject => Self::EmbeddedObject,
        }
    }
}

fn trace_tables(document: &Document, page: u32) -> Vec<TraceTableSizing> {
    document
        .tables()
        .filter(|(block, _)| block.page == Some(page))
        .map(|(block, table)| TraceTableSizing {
            object_id: block.id.to_string(),
            page,
            bbox: block.bbox,
            rows: table.rows,
            columns: table.columns,
            column_widths_pt: table.column_widths_pt.clone(),
            detector: table.detector.clone(),
        })
        .collect()
}

fn trace_pagination(document: &Document, page: u32) -> Vec<TracePaginationDecision> {
    document
        .blocks_on_page(page)
        .map(|block| TracePaginationDecision {
            object_id: block.id.to_string(),
            kind: block.kind,
            page,
            bbox: block.bbox_on_page(page),
            reading_order: block.reading_order,
        })
        .collect()
}

fn selected_evidence(
    document: &Document,
    source: &DocumentSource,
    target: &TraceTarget,
    render_fingerprint: String,
    glyph_coverage: f32,
) -> Result<Vec<EvidenceRecord>, DocsightError> {
    let object_ids = match &target.selector {
        TraceSelector::Object { id } => vec![
            ObjectId::from_raw(id)
                .map_err(|_| DocsightError::ObjectNotFound { object: id.clone() })?,
        ],
        TraceSelector::Page { page } => document
            .blocks_on_page(*page)
            .map(|block| block.id)
            .collect(),
        TraceSelector::Region { page, bbox } => document
            .blocks_on_page(*page)
            .filter(|block| {
                block
                    .bbox_on_page(*page)
                    .is_some_and(|block_bbox| block_bbox.intersects(*bbox))
            })
            .map(|block| block.id)
            .collect(),
    };
    object_ids
        .iter()
        .map(|id| {
            compute_evidence(
                document,
                source,
                id,
                Some(render_fingerprint.clone()),
                glyph_coverage,
            )
        })
        .collect()
}

pub fn reproduction_fingerprint_prepared(
    prepared: &PreparedDocument<'_>,
) -> Result<ReproductionFingerprint, DocsightError> {
    if let Some(docx) = prepared.docx() {
        let laid_out = docx.laid_out();
        return reproduction_fingerprint_from_parts(
            prepared.source(),
            Some(&laid_out.document),
            Some(&laid_out.fonts),
        );
    }
    reproduction_fingerprint_from_parts(prepared.source(), None, None)
}

pub fn reproduction_fingerprint(
    source: &DocumentSource,
) -> Result<ReproductionFingerprint, DocsightError> {
    match source.format() {
        DocumentFormat::Docx => {
            let prepared = PreparedDocument::open(source, None)?;
            reproduction_fingerprint_prepared(&prepared)
        }
        DocumentFormat::Pdf => reproduction_fingerprint_from_parts(source, None, None),
    }
}

fn reproduction_fingerprint_from_parts(
    source: &DocumentSource,
    docx_document: Option<&Document>,
    docx_fonts: Option<&docsight_fonts::FontBook>,
) -> Result<ReproductionFingerprint, DocsightError> {
    let engine = format!("docsight {}", env!("CARGO_PKG_VERSION"));
    let ooxml_engine = format!("docsight-ooxml {}", env!("CARGO_PKG_VERSION"));
    let pdf_engine = format!(
        "docsight-pdf {};fonts={};semantics={}",
        env!("CARGO_PKG_VERSION"),
        docsight_pdf::FONT_BACKEND_ID,
        docsight_pdf::RECONSTRUCTION_ID
    );
    let raster_engine = format!("docsight-render {}", env!("CARGO_PKG_VERSION"));
    let fonts = if source.format() == docsight_core::DocumentFormat::Docx {
        let document = docx_document.ok_or_else(|| DocsightError::BackendFailure {
            backend: "docsight-render".to_owned(),
            message: "DOCX reproduction fingerprint requires a prepared document".to_owned(),
        })?;
        let mut digests = document
            .resources
            .iter()
            .filter(|resource| resource.kind == docsight_core::ResourceKind::Font)
            .map(|resource| {
                resource
                    .content_sha256
                    .as_deref()
                    .ok_or_else(|| DocsightError::MalformedDocument {
                        message: "a resolved font resource has no content digest".to_owned(),
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        digests.sort_unstable();
        let owned_fonts;
        let font_book = match docx_fonts {
            Some(book) => book,
            None => {
                owned_fonts = docsight_fonts::FontBook::normalized()?;
                &owned_fonts
            }
        };
        if font_book.has_external_fonts() {
            format!(
                "layout:{}|raster:{}|external_fonts:{}",
                sha256_hex(digests.join("|").as_bytes()),
                crate::raster_font_fingerprint(),
                font_book.fingerprint()
            )
        } else {
            format!(
                "layout:{}|raster:{}",
                sha256_hex(digests.join("|").as_bytes()),
                crate::raster_font_fingerprint()
            )
        }
    } else {
        format!(
            "pdf-embedded-font-programs-v2/{}",
            docsight_pdf::FONT_BACKEND_ID
        )
    };
    let layout_profile = match source.format() {
        DocumentFormat::Docx => docsight_fonts::NORMALIZED_PROFILE,
        DocumentFormat::Pdf => docsight_pdf::RECONSTRUCTION_ID,
    }
    .to_owned();
    let values = [
        source.sha256(),
        &engine,
        &ooxml_engine,
        &pdf_engine,
        &raster_engine,
        &fonts,
        &layout_profile,
    ];
    let result_fingerprint = sha256_hex(&values.join("|").into_bytes());
    Ok(ReproductionFingerprint {
        engine,
        ooxml_engine,
        pdf_engine,
        raster_engine,
        fonts,
        layout_profile,
        result_fingerprint,
    })
}

fn validate_trace_manifest(manifest: &TraceManifest) -> Result<(), DocsightError> {
    if manifest.schema != TRACE_SCHEMA {
        return Err(DocsightError::MalformedDocument {
            message: "trace schema is not supported".to_owned(),
        });
    }
    if manifest.source.document_sha256.len() != 64
        || !manifest
            .source
            .document_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(DocsightError::MalformedDocument {
            message: "trace document SHA-256 is invalid".to_owned(),
        });
    }
    if manifest.raster.media_type != "image/png" {
        return Err(DocsightError::MalformedDocument {
            message: "trace raster media type is not image/png".to_owned(),
        });
    }
    if manifest.decision_coverage.table_sizing == TraceDecisionStatus::NotApplicable
        && !manifest.table_sizing.is_empty()
    {
        return Err(DocsightError::MalformedDocument {
            message: "trace contains table-sizing decisions marked not applicable".to_owned(),
        });
    }
    if manifest.decision_coverage.pagination == TraceDecisionStatus::NotApplicable
        && !manifest.pagination.is_empty()
    {
        return Err(DocsightError::MalformedDocument {
            message: "trace contains pagination decisions marked not applicable".to_owned(),
        });
    }
    let unhashed = UnhashedDisplayList {
        page: manifest.display_list.page,
        page_bbox: manifest.display_list.page_bbox,
        operations: &manifest.display_list.operations,
        sha256: "",
    };
    if manifest.display_list.sha256 != canonical_sha256(&unhashed)? {
        return Err(DocsightError::VerificationFailed {
            message: "trace display list fingerprint is invalid".to_owned(),
        });
    }
    Ok(())
}

fn validate_proof_manifest(manifest: &ProofBundleManifest) -> Result<(), DocsightError> {
    if manifest.schema != PROOF_BUNDLE_SCHEMA {
        return Err(DocsightError::MalformedDocument {
            message: "proof bundle schema is not supported".to_owned(),
        });
    }
    validate_trace_manifest(&manifest.trace)?;
    let selected = selected_ids_from_manifest(manifest)?;
    let evidence_ids = manifest
        .evidence
        .iter()
        .map(|evidence| evidence.object_id.to_string())
        .collect::<Vec<_>>();
    if selected != evidence_ids {
        return Err(DocsightError::MalformedDocument {
            message: "proof bundle evidence does not match its selected target".to_owned(),
        });
    }
    if let Some(crop) = &manifest.crop
        && (crop.media_type != "image/png" || crop.sha256.len() != 64)
    {
        return Err(DocsightError::MalformedDocument {
            message: "proof crop metadata is invalid".to_owned(),
        });
    }
    Ok(())
}

fn selected_ids_from_manifest(
    manifest: &ProofBundleManifest,
) -> Result<Vec<String>, DocsightError> {
    match &manifest.trace.target.selector {
        TraceSelector::Object { id } => Ok(vec![id.clone()]),
        TraceSelector::Page { .. } | TraceSelector::Region { .. } => Ok(manifest
            .evidence
            .iter()
            .map(|evidence| evidence.object_id.to_string())
            .collect()),
    }
}

#[derive(Serialize)]
struct UnhashedDisplayList<'a> {
    page: u32,
    page_bbox: Rect,
    operations: &'a [TraceDisplayOperation],
    sha256: &'static str,
}

struct HashingWriter {
    hasher: Sha256,
    bytes: u64,
}

impl HashingWriter {
    fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            bytes: 0,
        }
    }

    fn finish(self) -> (String, u64) {
        (format_sha256_hex(self.hasher.finalize().into()), self.bytes)
    }

    fn finalize_hex(self) -> String {
        self.finish().0
    }
}

impl std::io::Write for HashingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.checked_add(buf.len() as u64).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "artifact byte count overflowed u64",
            )
        })?;
        self.hasher.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct TeeHashingWriter {
    file: File,
    hasher: Sha256,
    bytes: u64,
}

impl TeeHashingWriter {
    fn new(file: File) -> Self {
        Self {
            file,
            hasher: Sha256::new(),
            bytes: 0,
        }
    }

    fn finish(mut self) -> Result<(File, String, u64), DocsightError> {
        self.file.flush().map_err(artifact_write_error)?;
        Ok((
            self.file,
            format_sha256_hex(self.hasher.finalize().into()),
            self.bytes,
        ))
    }
}

impl Write for TeeHashingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.file.write(buf)?;
        self.bytes = self.bytes.checked_add(written as u64).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "artifact byte count overflowed u64",
            )
        })?;
        self.hasher.update(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

fn digest_archive_streaming(entries: &[ArchiveEntry<'_>]) -> Result<String, DocsightError> {
    let mut file = anonymous_temp_file()?;
    {
        let mut buffered = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, &mut file);
        buffered = encode_archive_stream(buffered, entries)?;
        buffered.flush().map_err(artifact_write_error)?;
    }
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(artifact_read_error)?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; DEFAULT_IO_WINDOW_BYTES];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buf[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(artifact_read_error(error)),
        }
    }
    Ok(format_sha256_hex(hasher.finalize().into()))
}

fn archive_matches_bytes_streaming(
    entries: &[ArchiveEntry<'_>],
    expected: &[u8],
) -> Result<bool, DocsightError> {
    let mut file = anonymous_temp_file()?;
    {
        let mut buffered = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, &mut file);
        buffered = encode_archive_stream(buffered, entries)?;
        buffered.flush().map_err(artifact_write_error)?;
    }
    let len = file.metadata().map_err(artifact_read_error)?.len();
    if len != expected.len() as u64 {
        return Ok(false);
    }
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(artifact_read_error)?;
    let mut buf = [0_u8; DEFAULT_IO_WINDOW_BYTES];
    let mut offset = 0_usize;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => {
                let end = offset
                    .checked_add(read)
                    .ok_or_else(|| DocsightError::ResourceLimit {
                        resource: "artifact archive size".to_owned(),
                        limit: usize::MAX as u64,
                    })?;
                if expected.get(offset..end) != Some(&buf[..read]) {
                    return Ok(false);
                }
                offset = end;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(artifact_read_error(error)),
        }
    }
    Ok(offset == expected.len())
}

fn canonical_json<T: Serialize>(value: &T) -> Result<Vec<u8>, DocsightError> {
    serde_json::to_vec(value).map_err(|error| DocsightError::BackendFailure {
        backend: "artifact serializer".to_owned(),
        message: error.to_string(),
    })
}

fn canonical_sha256<T: Serialize>(value: &T) -> Result<String, DocsightError> {
    let mut writer = HashingWriter::new();
    serde_json::to_writer(&mut writer, value).map_err(|error| DocsightError::BackendFailure {
        backend: "artifact serializer".to_owned(),
        message: error.to_string(),
    })?;
    Ok(writer.finalize_hex())
}

fn deserialize_manifest<T: for<'de> Deserialize<'de>>(
    bytes: &[u8],
    artifact: &str,
) -> Result<T, DocsightError> {
    serde_json::from_slice(bytes).map_err(|error| DocsightError::MalformedDocument {
        message: format!("{artifact} manifest is invalid: {error}"),
    })
}

enum ArchiveEntry<'a> {
    Bytes(&'a str, &'a [u8]),
    Source(&'a str, &'a SourceData),
}

fn encode_archive_stream<W: Write + Seek>(
    writer: W,
    entries: &[ArchiveEntry<'_>],
) -> Result<W, DocsightError> {
    let mut zip_writer = ZipWriter::new(writer);
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .last_modified_time(zip::DateTime::default());
    for entry in entries {
        match entry {
            ArchiveEntry::Bytes(name, bytes) => {
                zip_writer
                    .start_file(*name, options)
                    .map_err(artifact_write_error)?;
                zip_writer.write_all(bytes).map_err(artifact_write_error)?;
            }
            ArchiveEntry::Source(name, source) => {
                zip_writer
                    .start_file(*name, options)
                    .map_err(artifact_write_error)?;
                source.write_to(&mut zip_writer)?;
            }
        }
    }
    zip_writer.finish().map_err(artifact_write_error)
}

fn write_archive_streaming(
    path: &Path,
    maximum: Option<u64>,
    resource: &str,
    entries: &[ArchiveEntry<'_>],
) -> Result<ArtifactWriteResult, DocsightError> {
    write_file_atomic(path, |file| {
        write_archive_to_file(file, path, maximum, resource, entries)
    })
}

fn write_archive_to_file(
    file: &mut std::fs::File,
    path: &Path,
    maximum: Option<u64>,
    resource: &str,
    entries: &[ArchiveEntry<'_>],
) -> Result<ArtifactWriteResult, DocsightError> {
    {
        let mut buffered = BufWriter::with_capacity(DEFAULT_IO_WINDOW_BYTES, &mut *file);
        buffered = encode_archive_stream(buffered, entries)?;
        buffered.flush().map_err(artifact_write_error)?;
    }
    let bytes = file
        .metadata()
        .map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    if let Some(limit) = maximum
        && bytes > limit
    {
        return Err(DocsightError::ResourceLimit {
            resource: resource.to_owned(),
            limit,
        });
    }
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; DEFAULT_IO_WINDOW_BYTES];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buf[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(source) => {
                return Err(DocsightError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
    }
    let sha256 = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(ArtifactWriteResult { sha256, bytes })
}

struct ZipEntryMeta {
    data_start: u64,
    size: u64,
}

fn open_bounded_archive_file(
    path: &Path,
    limit: Option<u64>,
    resource: &str,
) -> Result<(File, u64), DocsightError> {
    let file = File::open(path).map_err(|source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let file_len = file
        .metadata()
        .map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .len();
    if let Some(limit) = limit
        && file_len > limit
    {
        return Err(DocsightError::ResourceLimit {
            resource: resource.to_owned(),
            limit,
        });
    }
    Ok((file, file_len))
}

fn inspect_zip_entry<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
    expected_name: &str,
    limit: Option<u64>,
) -> Result<ZipEntryMeta, DocsightError> {
    let file = archive
        .by_index(index)
        .map_err(|error| DocsightError::MalformedDocument {
            message: format!("artifact entry is invalid: {error}"),
        })?;
    if file.name() != expected_name {
        return Err(DocsightError::MalformedDocument {
            message: "artifact entries are not canonical".to_owned(),
        });
    }
    if file.compression() != CompressionMethod::Stored || limit.is_some_and(|cap| file.size() > cap)
    {
        return Err(DocsightError::ResourceLimit {
            resource: format!("artifact entry {expected_name}"),
            limit: limit.unwrap_or(u64::MAX),
        });
    }
    Ok(ZipEntryMeta {
        data_start: file.data_start(),
        size: file.size(),
    })
}

fn read_zip_entry_bounded<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    index: usize,
    expected_name: &str,
    limit: Option<u64>,
) -> Result<Vec<u8>, DocsightError> {
    let mut file = archive
        .by_index(index)
        .map_err(|error| DocsightError::MalformedDocument {
            message: format!("artifact entry is invalid: {error}"),
        })?;
    if file.name() != expected_name {
        return Err(DocsightError::MalformedDocument {
            message: "artifact entries are not canonical".to_owned(),
        });
    }
    if file.compression() != CompressionMethod::Stored || limit.is_some_and(|cap| file.size() > cap)
    {
        return Err(DocsightError::ResourceLimit {
            resource: format!("artifact entry {expected_name}"),
            limit: limit.unwrap_or(u64::MAX),
        });
    }
    let expected_size = file.size();
    let mut entry = Vec::new();
    file.read_to_end(&mut entry).map_err(artifact_read_error)?;
    if entry.len() as u64 != expected_size {
        return Err(DocsightError::MalformedDocument {
            message: "artifact entry size is inconsistent".to_owned(),
        });
    }
    Ok(entry)
}

fn canonical_stored_zip_len(entries: &[(&str, u64)]) -> Result<u64, DocsightError> {
    let overflow_err = || DocsightError::ResourceLimit {
        resource: "artifact archive size".to_owned(),
        limit: u64::MAX,
    };
    let u32_max = u64::from(u32::MAX);
    let mut data_offset = 0_u64;
    let mut central_len = 0_u64;
    for (name, size) in entries {
        let name_len = name.len() as u64;
        let large_size = *size >= u32_max;
        let large_offset = data_offset >= u32_max;
        let local_zip64 = if large_size { 20_u64 } else { 0_u64 };
        let mut central_zip64_payload = 0_u64;
        if large_size {
            central_zip64_payload = central_zip64_payload
                .checked_add(16)
                .ok_or_else(overflow_err)?;
        }
        if large_offset {
            central_zip64_payload = central_zip64_payload
                .checked_add(8)
                .ok_or_else(overflow_err)?;
        }
        let central_zip64 = if central_zip64_payload > 0 {
            4_u64
                .checked_add(central_zip64_payload)
                .ok_or_else(overflow_err)?
        } else {
            0_u64
        };
        let local_header = 30_u64
            .checked_add(name_len)
            .and_then(|v| v.checked_add(local_zip64))
            .ok_or_else(overflow_err)?;
        let central_header = 46_u64
            .checked_add(name_len)
            .and_then(|v| v.checked_add(central_zip64))
            .ok_or_else(overflow_err)?;
        data_offset = data_offset
            .checked_add(local_header)
            .and_then(|v| v.checked_add(*size))
            .ok_or_else(overflow_err)?;
        central_len = central_len
            .checked_add(central_header)
            .ok_or_else(overflow_err)?;
    }
    let eocd_zip64 = if data_offset >= u32_max || central_len >= u32_max {
        76_u64
    } else {
        0_u64
    };
    data_offset
        .checked_add(central_len)
        .and_then(|v| v.checked_add(eocd_zip64))
        .and_then(|v| v.checked_add(22))
        .ok_or_else(overflow_err)
}

fn decode_archive(bytes: &[u8], expected: &[&str]) -> Result<Vec<Vec<u8>>, DocsightError> {
    let entries = decode_archive_flexible(bytes)?;
    if entries.len() != expected.len() {
        return Err(DocsightError::MalformedDocument {
            message: "artifact entry count is invalid".to_owned(),
        });
    }
    let mut data = Vec::with_capacity(entries.len());
    for ((name, entry), expected_name) in entries.into_iter().zip(expected) {
        if name != *expected_name {
            return Err(DocsightError::MalformedDocument {
                message: "artifact entries are not canonical".to_owned(),
            });
        }
        data.push(entry);
    }
    Ok(data)
}

fn decode_archive_flexible(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, DocsightError> {
    let cursor = Cursor::new(bytes);
    let mut archive =
        ZipArchive::new(cursor).map_err(|error| DocsightError::MalformedDocument {
            message: format!("artifact ZIP is invalid: {error}"),
        })?;
    let entry_count = archive.len();
    if entry_count > 3 {
        return Err(DocsightError::ResourceLimit {
            resource: "artifact entries".to_owned(),
            limit: 3,
        });
    }
    let mut entries = Vec::with_capacity(entry_count);
    for index in 0..entry_count {
        let mut file =
            archive
                .by_index(index)
                .map_err(|error| DocsightError::MalformedDocument {
                    message: format!("artifact entry is invalid: {error}"),
                })?;
        let name = file.name().to_owned();
        if !matches!(name.as_str(), "manifest.json" | "source.bin" | "crop.png") {
            return Err(DocsightError::MalformedDocument {
                message: "artifact contains an unsupported entry".to_owned(),
            });
        }
        if file.compression() != CompressionMethod::Stored {
            return Err(DocsightError::ResourceLimit {
                resource: format!("artifact entry {name}"),
                limit: 0,
            });
        }
        let mut entry = Vec::new();
        file.read_to_end(&mut entry).map_err(artifact_read_error)?;
        if entry.len() as u64 != file.size() {
            return Err(DocsightError::MalformedDocument {
                message: "artifact entry size is inconsistent".to_owned(),
            });
        }
        entries.push((name, entry));
    }
    Ok(entries)
}

fn artifact_write_error(error: impl std::fmt::Display) -> DocsightError {
    DocsightError::BackendFailure {
        backend: "artifact writer".to_owned(),
        message: error.to_string(),
    }
}

fn artifact_read_error(error: std::io::Error) -> DocsightError {
    DocsightError::MalformedDocument {
        message: format!("artifact entry cannot be read: {error}"),
    }
}

#[allow(dead_code)]
fn checked_len(length: usize, resource: &str) -> Result<u64, DocsightError> {
    u64::try_from(length).map_err(|_| DocsightError::ResourceLimit {
        resource: resource.to_owned(),
        limit: u64::MAX,
    })
}

fn format_sha256_hex(digest: [u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    format_sha256_hex(Sha256::digest(bytes).into())
}
