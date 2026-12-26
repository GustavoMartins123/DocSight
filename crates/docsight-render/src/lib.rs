mod contact_sheet;
mod docx_raster;
pub mod hit;
pub mod trace;

pub use contact_sheet::*;
use docsight_core::{
    ByteLru, Diagnostic, DocsightError, Document, DocumentFormat, DocumentSource, Rect,
    ResourceBudget, write_all,
};
use docsight_ingest::{ingest_docx_with_archive, ingest_docx_with_archive_and_budget};
use docsight_pdf::{PdfDocument, RasterizedPage};
use docx_raster::rasterize_docx_page;
pub use hit::*;
use serde::Serialize;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::path::Path;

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

pub(crate) struct PreparedDocx<'a> {
    laid_out: std::sync::Arc<docsight_layout::LaidOutDocument>,
    archive: RefCell<Option<docsight_ooxml::DocxArchive<'a>>>,
    image_cache: RefCell<ByteLru<String, docsight_core::DecodedImage>>,
}

pub(crate) struct PreparedPdf<'a> {
    pdf: PdfDocument<'a>,
    document: OnceCell<Document>,
}

enum PreparedInner<'a> {
    Docx(Box<PreparedDocx<'a>>),
    Pdf(Box<PreparedPdf<'a>>),
}

pub struct PreparedDocument<'a> {
    source: &'a DocumentSource,
    inner: PreparedInner<'a>,
    metrics: PreparedSessionMetrics,
    budget: ResourceBudget,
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
                        image_cache: RefCell::new(ByteLru::new(budget.image_cache_bytes)),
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
                image_cache: RefCell::new(ByteLru::new(budget.image_cache_bytes)),
            })),
            metrics: PreparedSessionMetrics::default(),
            budget: budget.clone(),
        })
    }

    pub fn budget(&self) -> &ResourceBudget {
        &self.budget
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

    pub(crate) fn docx(&self) -> Option<&PreparedDocx<'a>> {
        match &self.inner {
            PreparedInner::Docx(docx) => Some(docx),
            PreparedInner::Pdf(_) => None,
        }
    }

    pub(crate) fn pdf(&self) -> Option<&PdfDocument<'a>> {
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

impl PreparedDocx<'_> {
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

    pub(crate) fn into_png(self) -> Vec<u8> {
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
    docx: &PreparedDocx<'a>,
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
        prepared.budget.max_raster_pixels,
    )?;
    prepared.record_raster(output_mode);
    Ok(rendered)
}

fn ensure_page_images_decoded<'a>(
    source: &'a DocumentSource,
    archive: &mut Option<docsight_ooxml::DocxArchive<'a>>,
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
            None => archive.insert(docsight_ooxml::DocxArchive::open_with_budget(
                source.bytes(),
                budget,
            )?),
        };
        let bytes = open_archive
            .read_media_part(&image.target)?
            .ok_or_else(|| DocsightError::MalformedDocument {
                message: format!(
                    "image resource {} for object {} is absent",
                    image.target, image.object_id
                ),
            })?;
        let data = if bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]) {
            docsight_core::decode_png(&bytes)?
        } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            docsight_core::decode_jpeg(&bytes)?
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
    pdf: &PreparedPdf<'_>,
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
    let png_bytes = u64::try_from(raster.png.len()).map_err(|_| DocsightError::ResourceLimit {
        resource: "raster PNG bytes".to_owned(),
        limit: docsight_core::MAX_RASTER_OUTPUT_BYTES,
    })?;
    if png_bytes > docsight_core::MAX_RASTER_OUTPUT_BYTES {
        return Err(DocsightError::ResourceLimit {
            resource: "raster PNG bytes".to_owned(),
            limit: docsight_core::MAX_RASTER_OUTPUT_BYTES,
        });
    }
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
