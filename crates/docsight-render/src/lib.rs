mod contact_sheet;
mod docx_raster;
pub mod hit;
pub mod overlay;
pub mod svg;
pub mod trace;

pub use contact_sheet::*;
use docsight_core::{
    ByteLru, Diagnostic, DocsightError, Document, DocumentFormat, DocumentSource, Rect,
    ResourceBudget, write_all,
};
use docsight_ingest::{ingest_docx_with_archive, ingest_docx_with_archive_and_budget};
use docsight_pdf::{PdfDocument, PreparedPdfPage, RasterizedPage};
use docx_raster::{DocxBandRasterizer, rasterize_docx_page, rasterize_docx_page_to_writer};
pub use hit::*;
pub use overlay::{
    DebugBox, RenderFormat, RenderOverlayOptions, collect_page_debug_boxes,
    draw_debug_overlays_on_band,
};
use serde::Serialize;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
pub use svg::render_prepared_svg_to_writer;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RenderOutputMode {
    PixelsOnly,
    #[default]
    PngAndPixels,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PreparedSessionStats {
    pub ingest_count: u64,
    pub document_materializations: u64,
    pub raster_count: u64,
    pub page_png_encode_count: u64,
    pub png_encode_count: u64,
    pub pdf_page_parses: u64,
    pub pdf_page_cache_hits: u64,
    pub pdf_image_decodes: u64,
}

#[derive(Default)]
struct PreparedSessionMetrics {
    ingest_count: Cell<u64>,
    document_materializations: Cell<u64>,
    raster_count: Cell<u64>,
    page_png_encode_count: Cell<u64>,
    png_encode_count: Cell<u64>,
}

pub(crate) struct PreparedDocx {
    laid_out: std::sync::Arc<docsight_layout::LaidOutDocument>,
    archive: RefCell<Option<docsight_ooxml::DocxArchive>>,
    image_cache: RefCell<ByteLru<String, docsight_core::DecodedImage>>,
}

pub(crate) struct PreparedPdf {
    pdf: PdfDocument,
    document: OnceCell<Document>,
}

pub(crate) enum PreparedInner {
    Docx(Box<PreparedDocx>),
    Pdf(Box<PreparedPdf>),
}

pub struct PreparedDocument<'a> {
    pub(crate) source: &'a DocumentSource,
    pub(crate) inner: PreparedInner,
    metrics: PreparedSessionMetrics,
    pub(crate) budget: ResourceBudget,
}

impl<'a> PreparedDocument<'a> {
    pub fn open(source: &'a DocumentSource, password: Option<&str>) -> Result<Self, DocsightError> {
        Self::open_with_password(source, password.map_or(b"".as_slice(), str::as_bytes))
    }

    pub fn open_with_password(
        source: &'a DocumentSource,
        password: &[u8],
    ) -> Result<Self, DocsightError> {
        Self::open_with_password_and_budget(source, password, &ResourceBudget::default())
    }

    pub fn open_with_password_and_budget(
        source: &'a DocumentSource,
        password: &[u8],
        budget: &ResourceBudget,
    ) -> Result<Self, DocsightError> {
        budget.validate()?;
        match source.format() {
            DocumentFormat::Docx if !password.is_empty() => Err(DocsightError::InvalidArgument {
                message: "a PDF password cannot be applied to a DOCX document".to_owned(),
            }),
            DocumentFormat::Docx => {
                let (laid_out, archive) = if budget == &ResourceBudget::default() {
                    ingest_docx_with_archive(source)?
                } else {
                    ingest_docx_with_archive_and_budget(source, budget)?
                };
                let laid_out = std::sync::Arc::new(laid_out);
                Ok(Self {
                    source,
                    inner: PreparedInner::Docx(Box::new(PreparedDocx {
                        laid_out,
                        archive: RefCell::new(Some(archive)),
                        image_cache: RefCell::new(ByteLru::new(
                            budget.image_cache_bytes.unwrap_or(usize::MAX),
                        )),
                    })),
                    metrics: PreparedSessionMetrics {
                        ingest_count: Cell::new(1),
                        document_materializations: Cell::new(1),
                        raster_count: Cell::new(0),
                        page_png_encode_count: Cell::new(0),
                        png_encode_count: Cell::new(0),
                    },
                    budget: budget.clone(),
                })
            }
            DocumentFormat::Pdf => {
                let pdf = PdfDocument::open_with_password_and_budget(source, password, budget)?;
                Ok(Self {
                    source,
                    inner: PreparedInner::Pdf(Box::new(PreparedPdf {
                        pdf,
                        document: OnceCell::new(),
                    })),
                    metrics: PreparedSessionMetrics {
                        ingest_count: Cell::new(1),
                        document_materializations: Cell::new(0),
                        raster_count: Cell::new(0),
                        page_png_encode_count: Cell::new(0),
                        png_encode_count: Cell::new(0),
                    },
                    budget: budget.clone(),
                })
            }
        }
    }

    pub fn from_laid_out_docx(
        source: &'a DocumentSource,
        laid_out: std::sync::Arc<docsight_layout::LaidOutDocument>,
    ) -> Result<Self, DocsightError> {
        Self::from_laid_out_docx_with_budget(source, laid_out, &ResourceBudget::default())
    }

    pub fn from_laid_out_docx_with_budget(
        source: &'a DocumentSource,
        laid_out: std::sync::Arc<docsight_layout::LaidOutDocument>,
        budget: &ResourceBudget,
    ) -> Result<Self, DocsightError> {
        budget.validate()?;
        if source.format() != DocumentFormat::Docx {
            return Err(DocsightError::InvalidArgument {
                message: "cached DOCX layout requires a DOCX source".to_owned(),
            });
        }
        Ok(Self {
            source,
            inner: PreparedInner::Docx(Box::new(PreparedDocx {
                laid_out,
                archive: RefCell::new(None),
                image_cache: RefCell::new(ByteLru::new(
                    budget.image_cache_bytes.unwrap_or(usize::MAX),
                )),
            })),
            metrics: PreparedSessionMetrics::default(),
            budget: budget.clone(),
        })
    }

    pub fn budget(&self) -> &ResourceBudget {
        &self.budget
    }

    pub fn with_memory_coordinator(
        mut self,
        coordinator: Arc<docsight_core::MemoryCoordinator>,
    ) -> Self {
        if let PreparedInner::Pdf(pdf) = self.inner {
            let updated = pdf.pdf.with_memory_coordinator(coordinator);
            self.inner = PreparedInner::Pdf(Box::new(PreparedPdf {
                pdf: updated,
                document: pdf.document,
            }));
        }
        self
    }

    pub fn cached_bytes(&self) -> usize {
        match &self.inner {
            PreparedInner::Docx(docx) => docx
                .image_cache
                .borrow()
                .current_bytes()
                .saturating_add(docx.laid_out.fonts.cached_bytes()),
            PreparedInner::Pdf(pdf) => pdf.pdf.cached_bytes(),
        }
    }

    pub fn trim_caches_to_fraction(&self, retain_fraction: f64) -> usize {
        match &self.inner {
            PreparedInner::Docx(docx) => docx
                .image_cache
                .borrow_mut()
                .trim_to_fraction(retain_fraction)
                .saturating_add(docx.laid_out.fonts.trim_caches_to_fraction(retain_fraction)),
            PreparedInner::Pdf(pdf) => pdf.pdf.trim_caches_to_fraction(retain_fraction),
        }
    }

    pub fn docx_image_cache_stats(&self) -> Option<(usize, usize, u64)> {
        match &self.inner {
            PreparedInner::Docx(docx) => {
                let cache = docx.image_cache.borrow();
                Some((cache.len(), cache.current_bytes(), cache.evictions()))
            }
            PreparedInner::Pdf(_) => None,
        }
    }

    pub fn pdf_cache_stats(&self) -> Option<docsight_pdf::PdfDocumentStats> {
        match &self.inner {
            PreparedInner::Docx(_) => None,
            PreparedInner::Pdf(pdf) => Some(pdf.pdf.stats()),
        }
    }

    pub fn source(&self) -> &'a DocumentSource {
        self.source
    }

    pub fn document(&self) -> Result<&Document, DocsightError> {
        match &self.inner {
            PreparedInner::Docx(docx) => Ok(&docx.laid_out.document),
            PreparedInner::Pdf(pdf) => {
                if let Some(document) = pdf.document.get() {
                    return Ok(document);
                }
                let document = pdf.pdf.to_document()?;
                self.metrics.document_materializations.set(
                    self.metrics
                        .document_materializations
                        .get()
                        .saturating_add(1),
                );
                let _ = pdf.document.set(document);
                pdf.document
                    .get()
                    .ok_or_else(|| DocsightError::BackendFailure {
                        backend: "docsight-render".to_owned(),
                        message: "prepared PDF document cache failed to initialize".to_owned(),
                    })
            }
        }
    }

    pub fn stats(&self) -> PreparedSessionStats {
        let (pdf_page_parses, pdf_page_cache_hits, pdf_image_decodes) = match &self.inner {
            PreparedInner::Docx(_) => (0, 0, 0),
            PreparedInner::Pdf(pdf) => {
                let stats = pdf.pdf.stats();
                (
                    stats.page_parses,
                    stats.page_cache_hits,
                    stats.image_decodes,
                )
            }
        };
        PreparedSessionStats {
            ingest_count: self.metrics.ingest_count.get(),
            document_materializations: self.metrics.document_materializations.get(),
            raster_count: self.metrics.raster_count.get(),
            page_png_encode_count: self.metrics.page_png_encode_count.get(),
            png_encode_count: self.metrics.png_encode_count.get(),
            pdf_page_parses,
            pdf_page_cache_hits,
            pdf_image_decodes,
        }
    }

    pub fn docx_archive_stats(&self) -> Option<docsight_ooxml::ArchiveStats> {
        match &self.inner {
            PreparedInner::Docx(docx) => docx.archive.borrow().as_ref().map(|a| a.stats()),
            PreparedInner::Pdf(_) => None,
        }
    }

    pub(crate) fn docx(&self) -> Option<&PreparedDocx> {
        match &self.inner {
            PreparedInner::Docx(docx) => Some(docx),
            PreparedInner::Pdf(_) => None,
        }
    }

    pub(crate) fn pdf(&self) -> Option<&PdfDocument> {
        match &self.inner {
            PreparedInner::Docx(_) => None,
            PreparedInner::Pdf(pdf) => Some(&pdf.pdf),
        }
    }

    pub(crate) fn record_raster(&self, output_mode: RenderOutputMode) {
        self.metrics
            .raster_count
            .set(self.metrics.raster_count.get().saturating_add(1));
        if output_mode == RenderOutputMode::PngAndPixels {
            self.metrics
                .page_png_encode_count
                .set(self.metrics.page_png_encode_count.get().saturating_add(1));
            self.record_png_encode();
        }
    }

    pub(crate) fn record_png_encode(&self) {
        self.metrics
            .png_encode_count
            .set(self.metrics.png_encode_count.get().saturating_add(1));
    }
}

impl PreparedDocx {
    pub(crate) fn laid_out(&self) -> &docsight_layout::LaidOutDocument {
        &self.laid_out
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum RenderTarget {
    Page { page: u32 },
    Region { page: u32, bbox: Rect },
    Object { id: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenderRequest {
    pub target: RenderTarget,
    pub dpi: u16,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RenderMetadata {
    pub page: u32,
    pub dpi: u16,
    pub bbox: Rect,
    pub width_px: u32,
    pub height_px: u32,
    pub media_type: &'static str,
}

pub use docsight_core::encode_png;
pub use docx_raster::{glyph_coverage, raster_font_fingerprint};

pub fn glyph_coverage_prepared(prepared: &PreparedDocument<'_>) -> Result<f32, DocsightError> {
    match &prepared.inner {
        PreparedInner::Docx(docx) => {
            let mut total = 0_u64;
            let mut covered = 0_u64;
            for page in &docx.laid_out.pages {
                for run in &page.runs {
                    let face =
                        docx.laid_out
                            .fonts
                            .resolve(&run.font_family, run.bold, run.italic)?;
                    let (run_covered, run_total) = face.glyph_coverage(&run.text)?;
                    total += run_total;
                    covered += run_covered;
                }
            }
            Ok(if total == 0 {
                1.0
            } else {
                covered as f32 / total as f32
            })
        }
        PreparedInner::Pdf(pdf) => pdf.pdf.glyph_coverage(),
    }
}

pub fn document_glyph_coverage(prepared: &PreparedDocument<'_>) -> Result<f32, DocsightError> {
    glyph_coverage_prepared(prepared)
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenderedImage {
    pub metadata: RenderMetadata,
    pub warnings: Vec<Diagnostic>,
    png: Vec<u8>,
    pixels: Vec<u8>,
}

impl RenderedImage {
    pub fn has_png(&self) -> bool {
        !self.png.is_empty()
    }

    pub fn png(&self) -> &[u8] {
        &self.png
    }

    pub fn into_png(self) -> Vec<u8> {
        self.png
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub fn write(&self, path: &Path) -> Result<(), DocsightError> {
        if self.png.is_empty() {
            return Err(DocsightError::InvalidArgument {
                message: "rendered image was produced without PNG encoding".to_owned(),
            });
        }
        write_all(path, &self.png)
    }
}

pub const DEFAULT_BAND_HEIGHT: u32 = docsight_pdf::DEFAULT_RASTER_BAND_HEIGHT;

enum PreparedBandInner<'a> {
    Docx {
        page: &'a docsight_layout::LaidOutPage,
        images: std::cell::Ref<'a, ByteLru<String, docsight_core::DecodedImage>>,
        bypassed: BTreeMap<String, docsight_core::DecodedImage>,
        fonts: &'a docsight_fonts::FontBook,
        dpi: u16,
        crop: Option<Rect>,
        max_raster_pixels: u64,
    },
    Pdf(PreparedPdfPage),
}

pub struct PreparedPageRender<'a> {
    owner: &'a PreparedDocument<'a>,
    metadata: RenderMetadata,
    warnings: Vec<Diagnostic>,
    inner: PreparedBandInner<'a>,
}

impl<'a> PreparedPageRender<'a> {
    pub fn metadata(&self) -> &RenderMetadata {
        &self.metadata
    }

    pub fn warnings(&self) -> &[Diagnostic] {
        &self.warnings
    }

    pub fn into_warnings(self) -> Vec<Diagnostic> {
        self.warnings
    }

    pub fn band_session(&'a self, band_height: u32) -> Result<PageBandSession<'a>, DocsightError> {
        let session = match &self.inner {
            PreparedBandInner::Docx {
                page,
                images,
                bypassed,
                fonts,
                dpi,
                crop,
                max_raster_pixels,
            } => PageBandSessionInner::Docx(DocxBandRasterizer::new(
                page,
                *dpi,
                *crop,
                images,
                bypassed,
                fonts,
                *max_raster_pixels,
                band_height,
            )?),
            PreparedBandInner::Pdf(page) => {
                PageBandSessionInner::Pdf(Box::new(page.band_session(band_height)?))
            }
        };
        self.owner.record_raster(RenderOutputMode::PixelsOnly);
        Ok(PageBandSession(session))
    }
}

enum PageBandSessionInner<'a> {
    Docx(DocxBandRasterizer<'a>),
    Pdf(Box<docsight_pdf::PdfBandSession<'a>>),
}

pub struct PageBandSession<'a>(PageBandSessionInner<'a>);

impl PageBandSession<'_> {
    pub fn width_px(&self) -> u32 {
        match &self.0 {
            PageBandSessionInner::Docx(raster) => raster.width(),
            PageBandSessionInner::Pdf(raster) => raster.width_px(),
        }
    }

    pub fn height_px(&self) -> u32 {
        match &self.0 {
            PageBandSessionInner::Docx(raster) => raster.height(),
            PageBandSessionInner::Pdf(raster) => raster.height_px(),
        }
    }

    pub fn render_band(&mut self, y0: u32, band_h: u32) -> Result<&[u8], DocsightError> {
        match &mut self.0 {
            PageBandSessionInner::Docx(raster) => raster.render_band(y0, band_h),
            PageBandSessionInner::Pdf(raster) => raster.render_band(y0, band_h),
        }
    }
}

pub fn prepare_page_render<'a>(
    prepared: &'a PreparedDocument<'a>,
    request: &RenderRequest,
) -> Result<PreparedPageRender<'a>, DocsightError> {
    match &prepared.inner {
        PreparedInner::Docx(docx) => {
            let (page, crop_box, warnings) = resolve_docx_target(docx, request)?;
            let bypassed = {
                let mut archive = docx.archive.borrow_mut();
                let mut cache = docx.image_cache.borrow_mut();
                ensure_page_images_decoded(
                    prepared.source,
                    &mut archive,
                    page,
                    &mut cache,
                    &prepared.budget,
                )?
            };
            let images = docx.image_cache.borrow();
            let probe = DocxBandRasterizer::new(
                page,
                request.dpi,
                crop_box,
                &images,
                &bypassed,
                &docx.laid_out.fonts,
                prepared.budget.max_raster_pixels.unwrap_or(u64::MAX),
                1,
            )?;
            let metadata = RenderMetadata {
                page: page.number,
                dpi: request.dpi,
                bbox: probe.target(),
                width_px: probe.width(),
                height_px: probe.height(),
                media_type: "image/png",
            };
            drop(probe);
            Ok(PreparedPageRender {
                owner: prepared,
                metadata,
                warnings,
                inner: PreparedBandInner::Docx {
                    page,
                    images,
                    bypassed,
                    fonts: &docx.laid_out.fonts,
                    dpi: request.dpi,
                    crop: crop_box,
                    max_raster_pixels: prepared.budget.max_raster_pixels.unwrap_or(u64::MAX),
                },
            })
        }
        PreparedInner::Pdf(pdf) => {
            let (page_num, bbox, extra_warning) = resolve_pdf_target(prepared, pdf, request)?;
            let prepared_page = pdf.pdf.prepare_page_render(page_num, request.dpi, bbox)?;
            let mut warnings = prepared_page.warnings().to_vec();
            warnings.extend(extra_warning);
            let metadata = RenderMetadata {
                page: prepared_page.page(),
                dpi: prepared_page.dpi(),
                bbox: prepared_page.bbox(),
                width_px: prepared_page.width_px(),
                height_px: prepared_page.height_px(),
                media_type: "image/png",
            };
            Ok(PreparedPageRender {
                owner: prepared,
                metadata,
                warnings,
                inner: PreparedBandInner::Pdf(prepared_page),
            })
        }
    }
}

pub fn render_prepared_bands<F>(
    prepared: &PreparedDocument<'_>,
    request: &RenderRequest,
    band_height: u32,
    mut on_band: F,
) -> Result<(RenderMetadata, Vec<Diagnostic>), DocsightError>
where
    F: FnMut(u32, u32, &[u8]) -> Result<(), DocsightError>,
{
    let page_render = prepare_page_render(prepared, request)?;
    let metadata = page_render.metadata.clone();
    let warnings = page_render.warnings.clone();
    let mut session = page_render.band_session(band_height)?;
    let height = session.height_px();
    let mut y0 = 0_u32;
    while y0 < height {
        let active_h = band_height.min(height - y0);
        let band = session.render_band(y0, active_h)?;
        on_band(y0, active_h, band)?;
        y0 += active_h;
    }
    Ok((metadata, warnings))
}

pub fn render_prepared_with_options_to_writer<W: Write>(
    prepared: &PreparedDocument<'_>,
    request: &RenderRequest,
    format: RenderFormat,
    overlay: RenderOverlayOptions,
    writer: W,
) -> Result<(RenderMetadata, Vec<Diagnostic>, W), DocsightError> {
    overlay.validate()?;
    match format {
        RenderFormat::Png => {
            if !overlay.debug_boxes {
                return render_prepared_to_writer(prepared, request, writer);
            }
            let page_render = prepare_page_render(prepared, request)?;
            let metadata = page_render.metadata().clone();
            let warnings = page_render.warnings().to_vec();
            let document = prepared.document()?;
            let boxes = collect_page_debug_boxes(document, metadata.page);
            let mut session = page_render.band_session(DEFAULT_BAND_HEIGHT)?;
            let width_px = session.width_px();
            let height_px = session.height_px();
            let mut png = docsight_core::PngStreamWriter::new_rgb(writer, width_px, height_px)?;
            let row_bytes = usize::try_from(width_px)
                .ok()
                .and_then(|w| w.checked_mul(3))
                .ok_or_else(|| DocsightError::ResourceLimit {
                    resource: "raster row bytes".to_owned(),
                    limit: usize::MAX as u64,
                })?;
            let mut band_buf = Vec::new();
            let mut y0 = 0_u32;
            while y0 < height_px {
                let active_h = DEFAULT_BAND_HEIGHT.min(height_px - y0);
                let band = session.render_band(y0, active_h)?;
                band_buf.clear();
                band_buf.extend_from_slice(band);
                draw_debug_overlays_on_band(
                    &mut band_buf,
                    width_px,
                    height_px,
                    y0,
                    active_h,
                    metadata.bbox,
                    metadata.dpi,
                    &boxes,
                    overlay.labels,
                );
                for row in band_buf.chunks_exact(row_bytes) {
                    png.write_row(row)?;
                }
                y0 += active_h;
            }
            let writer = png.finish()?;
            prepared.record_png_encode();
            Ok((metadata, warnings, writer))
        }
        RenderFormat::Svg => render_prepared_svg_to_writer(prepared, request, overlay, writer),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PdfLayoutCausality {
    pub object_id: String,
    pub layout_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<docsight_pdf::PdfPageLayoutInfo>,
    pub warnings: Vec<Diagnostic>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ObjectLayoutExplanation {
    Docx(Box<docsight_layout::DocxLayoutCausality>),
    Pdf(Box<PdfLayoutCausality>),
}

pub fn explain_object_layout(
    prepared: &PreparedDocument<'_>,
    object_id: &str,
) -> Result<ObjectLayoutExplanation, DocsightError> {
    let document = prepared.document()?;
    let Some(object) = document.resolve_object(object_id)? else {
        return Err(DocsightError::ObjectNotFound {
            object: object_id.to_owned(),
        });
    };
    match &prepared.inner {
        PreparedInner::Docx(docx) => {
            let causality = docsight_layout::explain_docx_layout(
                document,
                &docx.laid_out.fonts,
                &prepared.budget,
                object_id,
            )?
            .ok_or_else(|| DocsightError::ObjectNotFound {
                object: object_id.to_owned(),
            })?;
            Ok(ObjectLayoutExplanation::Docx(Box::new(causality)))
        }
        PreparedInner::Pdf(pdf) => {
            let page_info = match object.page() {
                Some(page_num) => Some(pdf.pdf.page_layout_info(page_num)?),
                None => None,
            };
            let warnings = page_info
                .as_ref()
                .map(|info| info.warnings.clone())
                .unwrap_or_default();
            Ok(ObjectLayoutExplanation::Pdf(Box::new(PdfLayoutCausality {
                object_id: object_id.to_owned(),
                layout_mode: "fixed_pdf_geometry",
                page: page_info,
                warnings,
            })))
        }
    }
}

pub fn collect_prepared_font_requests(
    prepared: &PreparedDocument<'_>,
) -> Result<Vec<docsight_layout::FontDoctorRequest>, DocsightError> {
    match &prepared.inner {
        PreparedInner::Docx(docx) => Ok(docsight_layout::collect_document_font_requests(
            &docx.laid_out.document,
        )),
        PreparedInner::Pdf(pdf) => {
            let mut requests = Vec::new();
            for page_num in 1..=pdf.pdf.page_count() {
                let info = pdf.pdf.page_layout_info(page_num)?;
                for resource in info.font_resources {
                    let family = resource
                        .target
                        .strip_prefix("pdf-font:")
                        .unwrap_or(&resource.target)
                        .to_owned();
                    let cleaned = if let Some((_, tail)) = family.split_once('+') {
                        tail.to_owned()
                    } else {
                        family
                    };
                    if !cleaned.trim().is_empty() {
                        requests.push(docsight_layout::FontDoctorRequest {
                            family: cleaned,
                            bold: false,
                            italic: false,
                            alt_name: None,
                        });
                    }
                }
            }
            Ok(requests)
        }
    }
}

pub fn render_prepared_to_writer<W: Write>(
    prepared: &PreparedDocument<'_>,
    request: &RenderRequest,
    writer: W,
) -> Result<(RenderMetadata, Vec<Diagnostic>, W), DocsightError> {
    match &prepared.inner {
        PreparedInner::Docx(docx) => {
            let (page, crop_box, warnings) = resolve_docx_target(docx, request)?;
            let bypassed = {
                let mut archive = docx.archive.borrow_mut();
                let mut cache = docx.image_cache.borrow_mut();
                ensure_page_images_decoded(
                    prepared.source,
                    &mut archive,
                    page,
                    &mut cache,
                    &prepared.budget,
                )?
            };
            let images = docx.image_cache.borrow();
            let (metadata, warnings, writer) = rasterize_docx_page_to_writer(
                page,
                request.dpi,
                crop_box,
                warnings,
                &images,
                &bypassed,
                &docx.laid_out.fonts,
                prepared.budget.max_raster_pixels.unwrap_or(u64::MAX),
                writer,
            )?;
            prepared.record_raster(RenderOutputMode::PngAndPixels);
            Ok((metadata, warnings, writer))
        }
        PreparedInner::Pdf(pdf) => {
            let (page_num, bbox, extra_warning) = resolve_pdf_target(prepared, pdf, request)?;
            let (width_px, height_px, target_bbox, mut warnings, writer) = pdf
                .pdf
                .rasterize_to_png_writer(page_num, request.dpi, bbox, writer)?;
            warnings.extend(extra_warning);
            prepared.record_raster(RenderOutputMode::PngAndPixels);
            Ok((
                RenderMetadata {
                    page: page_num,
                    dpi: request.dpi,
                    bbox: target_bbox,
                    width_px,
                    height_px,
                    media_type: "image/png",
                },
                warnings,
                writer,
            ))
        }
    }
}

pub(crate) fn resolve_docx_target<'a>(
    docx: &'a PreparedDocx,
    request: &RenderRequest,
) -> Result<
    (
        &'a docsight_layout::LaidOutPage,
        Option<Rect>,
        Vec<Diagnostic>,
    ),
    DocsightError,
> {
    let laid_out = &docx.laid_out;
    let (page_num, crop_box, crop_object) = match &request.target {
        RenderTarget::Page { page } => (*page, None, None),
        RenderTarget::Region { page, bbox } => (*page, Some(*bbox), None),
        RenderTarget::Object { id } => {
            let (page, bbox) = object_crop_target(&laid_out.document, id)?;
            (page, Some(bbox), Some(id.clone()))
        }
    };
    let continuation_warning = crop_object
        .as_deref()
        .and_then(|id| continued_crop_warning(&laid_out.document, id, page_num));
    let page = laid_out
        .pages
        .iter()
        .find(|p| p.number == page_num)
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: format!("page {page_num}"),
        })?;
    let mut warnings = laid_out.document.warnings.clone();
    warnings.extend(continuation_warning);
    let crop_box = match (crop_box, crop_object) {
        (Some(bbox), Some(object)) => {
            let page_bbox = Rect::new(0.0, 0.0, page.width_pt, page.height_pt)?;
            let (clipped, was_clipped) = clip_object_crop(page_bbox, bbox, &object)?;
            if was_clipped {
                warnings.push(clipped_crop_warning(&object, page_num));
            }
            Some(clipped)
        }
        (bbox, None) => bbox,
        (None, Some(object)) => {
            return Err(DocsightError::UnsupportedFeature {
                feature: format!("object {object} has no crop geometry"),
            });
        }
    };
    Ok((page, crop_box, warnings))
}

pub(crate) fn resolve_pdf_target(
    prepared: &PreparedDocument<'_>,
    pdf: &PreparedPdf,
    request: &RenderRequest,
) -> Result<(u32, Option<Rect>, Option<Diagnostic>), DocsightError> {
    let document = &pdf.pdf;
    match &request.target {
        RenderTarget::Page { page } => Ok((*page, None, None)),
        RenderTarget::Region { page, bbox } => Ok((*page, Some(*bbox), None)),
        RenderTarget::Object { id } => {
            if id.starts_with("span_") {
                let (page, bbox) = document.locate_span(id)?;
                Ok((page, Some(bbox), None))
            } else {
                let doc = prepared.document()?;
                let (page, bbox) = object_crop_target(doc, id)?;
                let page_record = doc
                    .page(page)
                    .ok_or_else(|| DocsightError::ObjectNotFound {
                        object: format!("page {page}"),
                    })?;
                let page_bbox = Rect::new(0.0, 0.0, page_record.width_pt, page_record.height_pt)?;
                let (clipped, was_clipped) = clip_object_crop(page_bbox, bbox, id)?;
                let warning = was_clipped.then(|| clipped_crop_warning(id, page));
                Ok((page, Some(clipped), warning))
            }
        }
    }
}

pub fn render_prepared(
    prepared: &PreparedDocument<'_>,
    request: &RenderRequest,
    output_mode: RenderOutputMode,
) -> Result<RenderedImage, DocsightError> {
    match &prepared.inner {
        PreparedInner::Docx(docx) => render_docx_prepared(prepared, docx, request, output_mode),
        PreparedInner::Pdf(pdf) => render_pdf_prepared(prepared, pdf, request, output_mode),
    }
}

pub fn render_document(
    source: &DocumentSource,
    request: &RenderRequest,
) -> Result<RenderedImage, DocsightError> {
    render_document_with_password(source, request, b"")
}

pub fn render_document_with_password(
    source: &DocumentSource,
    request: &RenderRequest,
    password: &[u8],
) -> Result<RenderedImage, DocsightError> {
    let prepared = PreparedDocument::open_with_password(source, password)?;
    render_prepared(&prepared, request, RenderOutputMode::PngAndPixels)
}

pub fn render_docx(
    source: &DocumentSource,
    request: &RenderRequest,
) -> Result<RenderedImage, DocsightError> {
    if source.format() != DocumentFormat::Docx {
        return Err(DocsightError::UnsupportedOperation {
            operation: "DOCX rendering".to_owned(),
            format: source.format(),
        });
    }
    let prepared = PreparedDocument::open_with_password(source, b"")?;
    render_prepared(&prepared, request, RenderOutputMode::PngAndPixels)
}

fn render_docx_prepared<'a>(
    prepared: &PreparedDocument<'a>,
    docx: &PreparedDocx,
    request: &RenderRequest,
    output_mode: RenderOutputMode,
) -> Result<RenderedImage, DocsightError> {
    let laid_out = &docx.laid_out;
    let (page_num, crop_box, crop_object) = match &request.target {
        RenderTarget::Page { page } => (*page, None, None),
        RenderTarget::Region { page, bbox } => (*page, Some(*bbox), None),
        RenderTarget::Object { id } => {
            let (page, bbox) = object_crop_target(&laid_out.document, id)?;
            (page, Some(bbox), Some(id.clone()))
        }
    };
    let continuation_warning = crop_object
        .as_deref()
        .and_then(|id| continued_crop_warning(&laid_out.document, id, page_num));
    let page = laid_out
        .pages
        .iter()
        .find(|p| p.number == page_num)
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: format!("page {page_num}"),
        })?;
    let mut warnings = laid_out.document.warnings.clone();
    warnings.extend(continuation_warning);
    let crop_box = match (crop_box, crop_object) {
        (Some(bbox), Some(object)) => {
            let page_bbox = Rect::new(0.0, 0.0, page.width_pt, page.height_pt)?;
            let (clipped, was_clipped) = clip_object_crop(page_bbox, bbox, &object)?;
            if was_clipped {
                warnings.push(clipped_crop_warning(&object, page_num));
            }
            Some(clipped)
        }
        (bbox, None) => bbox,
        (None, Some(object)) => {
            return Err(DocsightError::UnsupportedFeature {
                feature: format!("object {object} has no crop geometry"),
            });
        }
    };
    let bypassed = {
        let mut archive = docx.archive.borrow_mut();
        let mut cache = docx.image_cache.borrow_mut();
        ensure_page_images_decoded(
            prepared.source,
            &mut archive,
            page,
            &mut cache,
            &prepared.budget,
        )?
    };
    let images = docx.image_cache.borrow();
    let rendered = rasterize_docx_page(
        page,
        request.dpi,
        crop_box,
        warnings,
        &images,
        &bypassed,
        &laid_out.fonts,
        output_mode,
        prepared.budget.max_raster_pixels.unwrap_or(u64::MAX),
    )?;
    prepared.record_raster(output_mode);
    Ok(rendered)
}

pub(crate) fn ensure_page_images_decoded(
    source: &DocumentSource,
    archive: &mut Option<docsight_ooxml::DocxArchive>,
    page: &docsight_layout::LaidOutPage,
    decoded: &mut ByteLru<String, docsight_core::DecodedImage>,
    budget: &ResourceBudget,
) -> Result<BTreeMap<String, docsight_core::DecodedImage>, DocsightError> {
    let mut bypassed = BTreeMap::new();
    for image in &page.images {
        if decoded.get(&image.target).is_some() || bypassed.contains_key(&image.target) {
            continue;
        }
        let open_archive = match archive.as_mut() {
            Some(existing) => existing,
            None => archive.insert(docsight_ooxml::DocxArchive::open_from_source(
                Arc::clone(source.source()),
                budget,
            )?),
        };
        let Some(mut reader) = open_archive.open_media_part(&image.target)? else {
            return Err(DocsightError::MalformedDocument {
                message: format!(
                    "image resource {} for object {} is absent",
                    image.target, image.object_id
                ),
            });
        };
        let mut prefix = [0_u8; 8];
        let mut prefix_len = 0_usize;
        while prefix_len < prefix.len() {
            match std::io::Read::read(&mut reader, &mut prefix[prefix_len..]) {
                Ok(0) => break,
                Ok(read) => prefix_len += read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(source) => {
                    return Err(DocsightError::Io {
                        path: std::path::PathBuf::from(&image.target),
                        source,
                    });
                }
            }
        }
        let head = &prefix[..prefix_len];
        let data = if head.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]) {
            let chained = std::io::Read::chain(std::io::Cursor::new(prefix), &mut reader);
            let decoded = docsight_core::decode_png_reader_with_limits(
                chained,
                budget.max_raster_pixels,
                None,
            )?;
            reader.finish()?;
            decoded
        } else if head.starts_with(&[0xff, 0xd8, 0xff]) {
            let mut bytes = head.to_vec();
            std::io::Read::read_to_end(&mut reader, &mut bytes).map_err(|source| {
                DocsightError::Io {
                    path: std::path::PathBuf::from(&image.target),
                    source,
                }
            })?;
            reader.finish()?;
            docsight_core::decode_jpeg_with_limit(&bytes, budget.max_raster_pixels)?
        } else {
            return Err(DocsightError::UnsupportedFeature {
                feature: format!(
                    "embedded image {} for object {} is not a supported PNG or JPEG",
                    image.target, image.object_id
                ),
            });
        };
        let entry_bytes = image
            .target
            .len()
            .saturating_add(data.rgba.len())
            .saturating_add(std::mem::size_of::<docsight_core::DecodedImage>())
            .saturating_add(64);
        if entry_bytes > decoded.max_bytes() {
            bypassed.insert(image.target.clone(), data);
        } else if !decoded.insert(image.target.clone(), data, entry_bytes) {
            return Err(DocsightError::BackendFailure {
                backend: "docsight-render".to_owned(),
                message: format!(
                    "decoded image cache rejected {} within its configured byte limit",
                    image.target
                ),
            });
        }
    }
    Ok(bypassed)
}

fn clip_object_crop(
    page_bbox: Rect,
    object_bbox: Rect,
    object: &str,
) -> Result<(Rect, bool), DocsightError> {
    let clipped =
        page_bbox
            .intersection(object_bbox)
            .ok_or_else(|| DocsightError::UnsupportedFeature {
                feature: format!("object {object} lies outside its assigned page"),
            })?;
    Ok((clipped, clipped != object_bbox))
}

pub fn render_pdf(
    source: &DocumentSource,
    request: &RenderRequest,
) -> Result<RenderedImage, DocsightError> {
    render_pdf_with_password(source, request, b"")
}

pub fn render_pdf_with_password(
    source: &DocumentSource,
    request: &RenderRequest,
    password: &[u8],
) -> Result<RenderedImage, DocsightError> {
    if source.format() != DocumentFormat::Pdf {
        return Err(DocsightError::UnsupportedOperation {
            operation: "PDF rendering".to_owned(),
            format: source.format(),
        });
    }
    let prepared = PreparedDocument::open_with_password(source, password)?;
    render_prepared(&prepared, request, RenderOutputMode::PngAndPixels)
}

fn render_pdf_prepared(
    prepared: &PreparedDocument<'_>,
    pdf: &PreparedPdf,
    request: &RenderRequest,
    output_mode: RenderOutputMode,
) -> Result<RenderedImage, DocsightError> {
    let emit_png = output_mode == RenderOutputMode::PngAndPixels;
    let document = &pdf.pdf;
    let raster = match &request.target {
        RenderTarget::Page { page } => {
            document.rasterize_with_output(*page, request.dpi, None, emit_png)?
        }
        RenderTarget::Region { page, bbox } => {
            document.rasterize_with_output(*page, request.dpi, Some(*bbox), emit_png)?
        }
        RenderTarget::Object { id } => {
            if id.starts_with("span_") {
                let (page, bbox) = document.locate_span(id)?;
                document.rasterize_with_output(page, request.dpi, Some(bbox), emit_png)?
            } else {
                let doc = prepared.document()?;
                let (page, bbox) = object_crop_target(doc, id)?;
                let page_record = doc
                    .page(page)
                    .ok_or_else(|| DocsightError::ObjectNotFound {
                        object: format!("page {page}"),
                    })?;
                let page_bbox = Rect::new(0.0, 0.0, page_record.width_pt, page_record.height_pt)?;
                let (clipped, was_clipped) = clip_object_crop(page_bbox, bbox, id)?;
                let mut raster =
                    document.rasterize_with_output(page, request.dpi, Some(clipped), emit_png)?;
                if was_clipped {
                    raster.warnings.push(clipped_crop_warning(id, page));
                }
                raster
            }
        }
    };
    let rendered = from_raster(raster)?;
    prepared.record_raster(output_mode);
    Ok(rendered)
}

fn object_crop_target(document: &Document, id: &str) -> Result<(u32, Rect), DocsightError> {
    let object = document
        .resolve_object(id)?
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: id.to_owned(),
        })?;
    let page = object
        .page()
        .ok_or_else(|| DocsightError::UnsupportedFeature {
            feature: format!("object {id} has no page placement"),
        })?;
    let bbox = object
        .bbox()
        .ok_or_else(|| missing_crop_geometry(document, &object, id))?;
    Ok((page, bbox))
}

fn missing_crop_geometry(
    document: &Document,
    object: &docsight_core::DocumentObject<'_>,
    id: &str,
) -> DocsightError {
    let anchor = match object {
        docsight_core::DocumentObject::Hyperlink(link) => {
            link.anchor_path.as_deref().and_then(|path| {
                document
                    .blocks
                    .iter()
                    .find(|block| block.source.path == path)
            })
        }
        other => other.anchor_block(),
    };
    let feature = match anchor {
        Some(block) if block.bbox.is_some() => format!(
            "object {id} has no crop geometry of its own; crop its anchoring block {} instead",
            block.id
        ),
        _ => format!("object {id} has no crop geometry"),
    };
    DocsightError::UnsupportedFeature { feature }
}

fn continued_crop_warning(document: &Document, id: &str, page: u32) -> Option<Diagnostic> {
    let block = document.find_block(id)?;
    let continued: Vec<String> = block
        .continuations
        .iter()
        .map(|continuation| continuation.page.to_string())
        .collect();
    if continued.is_empty() {
        return None;
    }
    Some(Diagnostic {
        code: "OBJECT_CROP_CONTINUES_ON_OTHER_PAGES".to_owned(),
        severity: docsight_core::DiagnosticSeverity::Warning,
        message: format!(
            "object {id} starts on page {page} and continues on pages {}",
            continued.join(", ")
        ),
        effect: "the crop contains only the first page fragment; crop each continuation page by its region to see the rest".to_owned(),
        object: Some(block.id),
        page: Some(page),
        occurrences: None,
    })
}

fn clipped_crop_warning(object: &str, page: u32) -> Diagnostic {
    Diagnostic {
        code: "OBJECT_CROP_CLIPPED_TO_PAGE".to_owned(),
        severity: docsight_core::DiagnosticSeverity::Warning,
        message: format!("object {object} extends beyond page {page}"),
        effect: "the crop contains only the portion intersecting the assigned page".to_owned(),
        object: docsight_core::ObjectId::from_raw(object).ok(),
        page: Some(page),
        occurrences: None,
    }
}

fn from_raster(raster: RasterizedPage) -> Result<RenderedImage, DocsightError> {
    Ok(RenderedImage {
        metadata: RenderMetadata {
            page: raster.page,
            dpi: raster.dpi,
            bbox: raster.bbox,
            width_px: raster.width_px,
            height_px: raster.height_px,
            media_type: "image/png",
        },
        warnings: raster.warnings,
        png: raster.png,
        pixels: raster.pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::clip_object_crop;
    use docsight_core::{DocsightError, Rect};

    #[test]
    fn object_crop_is_clipped_to_the_page() -> Result<(), DocsightError> {
        let page = Rect::new(0.0, 0.0, 100.0, 100.0)?;
        let object = Rect::new(10.0, 90.0, 80.0, 140.0)?;
        let (clipped, was_clipped) = clip_object_crop(page, object, "tbl_example")?;
        assert_eq!(clipped, Rect::new(10.0, 90.0, 80.0, 100.0)?);
        assert!(was_clipped);
        Ok(())
    }
}
