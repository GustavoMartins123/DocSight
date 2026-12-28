mod cff;
mod content;
mod crypt;
mod filters;
mod font;
mod function;
mod graphics;
mod icc;
mod images;
mod postscript;
mod raster;
mod reconstruction;
mod semantics;
mod syntax;
mod xmp;

use content::{
    ClipArena, ClipId, ContentCallbacks, ContentError, ContentResources, DisplayCommand,
    ExtGraphicsState, FontCache, FontInfo, FormXObject, LineCap, LineJoin, MAX_FORM_XOBJECT_DEPTH,
    Matrix, NestedContentConfig, PageTransform, Paint, PathSegment, Point, TextRun, VisualIssue,
    XObjectEntry, ext_graphics_states_from_resources, fonts_from_resources, parse_content,
    parse_content_into,
};
use crypt::Decryptor;
use docsight_core::{
    ByteLru, ByteSource, Diagnostic, DiagnosticSeverity, DocsightError, Document, DocumentFormat,
    DocumentMetadata, DocumentSource, ErrorLocation, Hyperlink, IrVersion, MemoryCoordinator,
    ObjectId, Overlay, OverlayKind, Page, PressureLevel, Rect, ResourceBudget, SliceSource,
    SourceSpan, validate_canonical,
};
use graphics::{
    ColorSpaceResolution, ParseArenas, PatternEntry, PatternResolution, RawSoftMask,
    ShadingFunction, ShadingGeometry, ShadingPattern, ShadingResolution, ShadingSpec,
    SoftMaskResolution, SoftMaskSpec, TiledPattern,
};
use images::{ImageColorSpace, color_space_to_rgba};
use raster::MIN_DPI;
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::rc::Rc;
use std::sync::Arc;
use syntax::{
    ObjectRef, StreamValue, Value, WindowCursor, Xref, XrefEntry, malformed,
    parse_object_from_cursor_with_limit, parse_xref_with_cursor,
};

pub const ENGINE_NAME: &str = "docsight-pdf-native";
pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const FONT_BACKEND_ID: &str = "truetype-native-v1/hayro-font-0.3.0/ps-outlines-v1";
pub const RECONSTRUCTION_ID: &str = "pdf-native-v4/alignment-v2/dictionary-normalization-v1";
pub use docsight_tables::MAX_INFERRED_TABLE_CELLS as PDF_MAX_INFERRED_TABLE_CELLS;
pub const MAX_PAGES: u32 = 10_000;
pub const MAX_ANNOTATIONS: u32 = 4_096;
pub use content::MAX_OPERATIONS as PDF_MAX_CONTENT_OPERATIONS;
pub use font::MAX_FONT_BYTES as PDF_MAX_FONT_BYTES;
pub const PDF_MAX_GLYPH_OUTLINE_POINTS: usize = postscript::MAX_POINTS;
pub const PDF_MAX_DICTIONARY_NORMALIZATIONS: usize = syntax::MAX_DICTIONARY_NORMALIZATIONS;
pub use raster::DEFAULT_BAND_HEIGHT as DEFAULT_RASTER_BAND_HEIGHT;
pub use raster::MIN_DPI as PDF_MIN_DPI;
pub use raster::{MAX_DPI as PDF_MAX_DPI, MAX_RASTER_PIXELS as PDF_MAX_RASTER_PIXELS};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PdfPageInfo {
    pub number: u32,
    pub width_pt: f32,
    pub height_pt: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PdfInfo {
    pub engine: &'static str,
    pub engine_version: &'static str,
    pub page_count: u32,
    pub pages: Vec<PdfPageInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PdfTextSpan {
    pub id: ObjectId,
    pub text: String,
    pub bbox: Rect,
    pub reading_order: u32,
    pub font_size_pt: f32,
    pub font_name: String,
    pub baseline_y_pt: f32,
    pub argb: u32,
    pub bold: bool,
    pub clipped: bool,
    pub synthetic: bool,
    pub confidence: f32,
    pub source: SourceSpan,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PdfPage {
    pub number: u32,
    pub width_pt: f32,
    pub height_pt: f32,
    pub spans: Vec<PdfTextSpan>,
    #[serde(skip_serializing)]
    pub warnings: Vec<Diagnostic>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RasterizedPage {
    pub page: u32,
    pub dpi: u16,
    pub bbox: Rect,
    pub width_px: u32,
    pub height_px: u32,
    pub png: Vec<u8>,
    pub pixels: Vec<u8>,
    pub warnings: Vec<Diagnostic>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PdfTracePoint {
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PdfTracePathSegment {
    Move {
        point: PdfTracePoint,
    },
    Line {
        point: PdfTracePoint,
    },
    Cubic {
        control_1: PdfTracePoint,
        control_2: PdfTracePoint,
        end: PdfTracePoint,
    },
    Close,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PdfTraceFillRule {
    Nonzero,
    EvenOdd,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PdfTraceClip {
    pub polygons: Vec<Vec<PdfTracePoint>>,
    pub fill_rule: PdfTraceFillRule,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PdfTraceLineCap {
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PdfTraceLineJoin {
    Miter,
    Round,
    Bevel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PdfTraceResourceKind {
    Font,
    GraphicsState,
    XObject,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PdfTraceResource {
    pub name: String,
    pub kind: PdfTraceResourceKind,
    pub target: String,
    pub content_sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PdfTraceDisplayOperation {
    Text {
        text: String,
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

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PdfBoxCoords {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PdfPageLayoutInfo {
    pub page: u32,
    pub width_pt: f32,
    pub height_pt: f32,
    pub media_box: PdfBoxCoords,
    pub crop_box: PdfBoxCoords,
    pub rotation: u16,
    pub user_unit: f32,
    pub content_stream_count: usize,
    pub font_resources: Vec<PdfTraceResource>,
    pub warnings: Vec<Diagnostic>,
}

pub struct PdfSvgPageData {
    pub trace: PdfTracePage,
    pub figure_images: Vec<Option<std::sync::Arc<docsight_core::DecodedImage>>>,
    pub type3_text_op_indices: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PdfTracePage {
    pub number: u32,
    pub width_pt: f32,
    pub height_pt: f32,
    pub spans: Vec<PdfTextSpan>,
    pub resources: Vec<PdfTraceResource>,
    pub operations: Vec<PdfTraceDisplayOperation>,
    pub warnings: Vec<Diagnostic>,
}

pub const DEFAULT_PARSED_PAGE_CACHE_ENTRIES: usize = 16;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum PageParseMode {
    MetadataOnly,
    GeometryAndText,
    FullRender,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PdfDocumentStats {
    pub page_parses: u64,
    pub page_cache_hits: u64,
    pub image_decodes: u64,
    pub cached_pages: usize,
    pub image_cache_entries: usize,
    pub image_cache_bytes: usize,
    pub image_cache_evictions: u64,
    pub object_stream_cache_entries: usize,
    pub object_stream_cache_bytes: usize,
    pub object_stream_cache_evictions: u64,
}

struct CachedPage {
    mode: PageParseMode,
    page: Rc<ParsedPage>,
}

struct ParsedPageCache {
    max_entries: usize,
    lru: ByteLru<u32, CachedPage>,
}

impl ParsedPageCache {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries,
            lru: ByteLru::new(max_bytes),
        }
    }

    fn get_if_satisfies(&mut self, number: u32, required: PageParseMode) -> Option<Rc<ParsedPage>> {
        let satisfies = self
            .lru
            .peek(&number)
            .is_some_and(|entry| entry.mode >= required);
        if !satisfies {
            return None;
        }
        self.lru.get(&number).map(|entry| Rc::clone(&entry.page))
    }

    fn insert(&mut self, number: u32, mode: PageParseMode, page: Rc<ParsedPage>) {
        if self.max_entries == 0 {
            return;
        }
        if self
            .lru
            .peek(&number)
            .is_some_and(|existing| existing.mode > mode)
        {
            return;
        }
        let entry_bytes = parsed_page_bytes(&page);
        if !self.lru.contains_key(&number) {
            while self.lru.len() >= self.max_entries {
                let before = self.lru.len();
                if !self.evict_oldest() || self.lru.len() >= before {
                    break;
                }
            }
        }
        let _ = self
            .lru
            .insert(number, CachedPage { mode, page }, entry_bytes);
    }

    fn evict_oldest(&mut self) -> bool {
        let current = self.lru.current_bytes();
        if current == 0 {
            return false;
        }
        let original_max = self.lru.max_bytes();
        self.lru.set_max_bytes(current.saturating_sub(1));
        self.lru.set_max_bytes(original_max);
        true
    }

    fn len(&self) -> usize {
        self.lru.len()
    }

    fn current_bytes(&self) -> usize {
        self.lru.current_bytes()
    }

    fn trim_to_fraction(&mut self, retain_fraction: f64) -> usize {
        self.lru.trim_to_fraction(retain_fraction)
    }
}

pub struct PreparedPdfPage {
    page_number: u32,
    public_page: Rect,
    target: Rect,
    dpi: u16,
    width_px: u32,
    height_px: u32,
    warnings: Vec<Diagnostic>,
    parsed: Rc<ParsedPage>,
    max_raster_pixels: u64,
    glyph_cache_bytes: usize,
}

impl PreparedPdfPage {
    pub fn page(&self) -> u32 {
        self.page_number
    }

    pub fn dpi(&self) -> u16 {
        self.dpi
    }

    pub fn bbox(&self) -> Rect {
        self.target
    }

    pub fn width_px(&self) -> u32 {
        self.width_px
    }

    pub fn height_px(&self) -> u32 {
        self.height_px
    }

    pub fn warnings(&self) -> &[Diagnostic] {
        &self.warnings
    }

    pub fn into_warnings(self) -> Vec<Diagnostic> {
        self.warnings
    }

    pub fn band_session(&self, band_height: u32) -> Result<PdfBandSession<'_>, DocsightError> {
        let rasterizer = raster::PdfBandRasterizer::new(
            &self.parsed.commands,
            &self.parsed.text_runs,
            &self.parsed.ap_commands,
            &self.parsed.ap_text_runs,
            &self.parsed.arenas.clip_arena,
            &self.parsed.arenas.outline_arena,
            &self.parsed.arenas.shading_arena,
            &self.parsed.arenas.pattern_arena,
            &self.parsed.arenas.soft_mask_arena,
            self.public_page,
            self.target,
            self.dpi,
            self.max_raster_pixels,
            self.glyph_cache_bytes,
            band_height,
        )?;
        Ok(PdfBandSession { rasterizer })
    }
}

pub struct PdfBandSession<'p> {
    rasterizer: raster::PdfBandRasterizer<'p>,
}

impl PdfBandSession<'_> {
    pub fn width_px(&self) -> u32 {
        self.rasterizer.width()
    }

    pub fn height_px(&self) -> u32 {
        self.rasterizer.height()
    }

    pub fn render_band(&mut self, y0: u32, band_h: u32) -> Result<&[u8], DocsightError> {
        self.rasterizer.render_band(y0, band_h)
    }

    pub fn glyph_cache_bytes(&self) -> usize {
        self.rasterizer.glyph_cache_bytes()
    }

    pub fn trim_caches_to_fraction(&mut self, retain_fraction: f64) -> usize {
        self.rasterizer.trim_caches_to_fraction(retain_fraction)
    }
}

pub struct PdfDocument {
    digest: String,
    doc_id: String,
    size_bytes: u64,
    store: ObjectStore,
    catalog_ref: ObjectRef,
    pages: Vec<PageRecord>,
    page_ref_to_number: BTreeMap<ObjectRef, u32>,
    widget_to_page: BTreeMap<ObjectRef, u32>,
    parsed_pages: RefCell<ParsedPageCache>,
    page_parses: Cell<u64>,
    page_cache_hits: Cell<u64>,
    image_decodes: Cell<u64>,
    font_cache: FontCache,
    image_cache: RefCell<ByteLru<ObjectRef, (XObjectEntry, bool)>>,
    header_offset: usize,
    budget: ResourceBudget,
    coordinator: Option<Arc<MemoryCoordinator>>,
}

impl PdfDocument {
    pub fn open(source: &DocumentSource) -> Result<Self, DocsightError> {
        Self::open_with_password(source, b"")
    }

    pub fn open_with_budget(
        source: &DocumentSource,
        budget: &ResourceBudget,
    ) -> Result<Self, DocsightError> {
        Self::open_with_password_and_budget(source, b"", budget)
    }

    pub fn open_with_password(
        source: &DocumentSource,
        password: &[u8],
    ) -> Result<Self, DocsightError> {
        Self::open_with_password_and_budget(source, password, &ResourceBudget::default())
    }

    pub fn open_with_password_and_budget(
        source: &DocumentSource,
        password: &[u8],
        budget: &ResourceBudget,
    ) -> Result<Self, DocsightError> {
        if source.format() != DocumentFormat::Pdf {
            return Err(DocsightError::UnsupportedOperation {
                operation: "PDF parsing".to_owned(),
                format: source.format(),
            });
        }
        Self::open_with_metadata(
            Arc::clone(source.source()),
            source.sha256().to_owned(),
            source.id(),
            source.size_bytes(),
            password,
            budget,
        )
    }

    pub fn open_from_source_with_password_and_budget(
        source: Arc<dyn ByteSource>,
        password: &[u8],
        budget: &ResourceBudget,
    ) -> Result<Self, DocsightError> {
        let digest = source
            .stream_sha256_hex()
            .map_err(|error| DocsightError::Io {
                path: source
                    .path()
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_else(|| std::path::PathBuf::from("<pdf-source>")),
                source: error,
            })?;
        let doc_id = format!("doc_{}", &digest[..32]);
        let size_bytes = source.len();
        Self::open_with_metadata(source, digest, doc_id, size_bytes, password, budget)
    }

    fn open_with_metadata(
        byte_source: Arc<dyn ByteSource>,
        digest: String,
        doc_id: String,
        size_bytes: u64,
        password: &[u8],
        budget: &ResourceBudget,
    ) -> Result<Self, DocsightError> {
        budget.validate()?;
        let probe_len = usize::try_from(
            byte_source
                .len()
                .min((docsight_core::MAX_PDF_HEADER_OFFSET + 6) as u64),
        )
        .map_err(|_| malformed("PDF header probe overflows usize"))?;
        let mut probe = vec![0_u8; probe_len];
        byte_source
            .read_exact_at(0, &mut probe)
            .map_err(|error| DocsightError::Io {
                path: byte_source
                    .path()
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_else(|| std::path::PathBuf::from("<pdf-source>")),
                source: error,
            })?;
        let header_offset = docsight_core::pdf_header_offset(&probe)
            .ok_or_else(|| malformed("missing PDF header"))?;
        let body_len = byte_source
            .len()
            .checked_sub(header_offset as u64)
            .ok_or_else(|| malformed("PDF header offset exceeds source length"))?;
        let shifted: Arc<dyn ByteSource> = Arc::new(
            SliceSource::new(byte_source, header_offset as u64, body_len)
                .map_err(|_| malformed("PDF body slice exceeds source length"))?,
        );
        let max_objects = budget.max_objects.unwrap_or(usize::MAX);
        let max_pages = budget.max_pages.unwrap_or(u32::MAX);
        let max_font_bytes = match budget.max_font_bytes {
            Some(bytes) => usize::try_from(bytes).map_err(|_| DocsightError::InvalidArgument {
                message: "max_font_bytes exceeds platform pointer range".to_owned(),
            })?,
            None => usize::MAX,
        };
        let image_cache_bytes = budget.image_cache_bytes.unwrap_or(usize::MAX);
        let object_stream_cache_bytes = budget.object_stream_cache_bytes.unwrap_or(usize::MAX);
        let font_cache_bytes = budget.font_cache_bytes.unwrap_or(usize::MAX);
        let mut cursor = WindowCursor::new(Arc::clone(&shifted));
        let xref = parse_xref_with_cursor(&mut cursor, max_objects)?;
        let root = match xref.trailer.get("Root") {
            Some(Value::Ref(reference)) => *reference,
            _ => return Err(malformed("trailer has no indirect Root reference")),
        };
        let mut store = ObjectStore {
            source: shifted,
            xref,
            cursor: RefCell::new(Some(cursor)),
            object_streams: RefCell::new(ByteLru::new(object_stream_cache_bytes)),
            decryptor: None,
            encrypt_ref: None,
            max_objects,
            max_decoded_stream_bytes: budget.max_memory_bytes,
        };
        if let Some(entry) = store.xref.trailer.get("Encrypt").cloned() {
            let encrypt_ref = match entry {
                Value::Ref(reference) => Some(reference),
                _ => None,
            };
            let mut dictionary = store.resolve_dict(&entry)?;
            if let Some(cf_value) = dictionary.get("CF").cloned()
                && !matches!(cf_value, Value::Null)
            {
                let mut cf_dict = store.resolve_dict(&cf_value)?;
                for value in cf_dict.values_mut() {
                    if matches!(value, Value::Ref(_)) {
                        *value = Value::Dict(store.resolve_dict(value)?);
                    }
                }
                dictionary.insert("CF".to_owned(), Value::Dict(cf_dict));
            }
            let first_id = match store.xref.trailer.get("ID") {
                Some(Value::Array(values)) => match values.first() {
                    Some(Value::String(bytes)) => bytes.clone(),
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            };
            store.encrypt_ref = encrypt_ref;
            store.decryptor = Some(Decryptor::from_encrypt_dictionary(
                &dictionary,
                &first_id,
                password,
            )?);
        }
        let mut pages = Vec::new();
        let mut page_ref_to_number = BTreeMap::new();
        let mut widget_to_page = BTreeMap::new();
        let mut active = BTreeSet::new();
        let catalog = store.resolve_dict(&Value::Ref(root))?;
        if !matches!(catalog.get("Type"), Some(Value::Name(value)) if value == "Catalog") {
            return Err(malformed("Root object is not a Catalog"));
        }
        let pages_root = match catalog.get("Pages") {
            Some(Value::Ref(reference)) => *reference,
            _ => return Err(malformed("Catalog has no indirect Pages reference")),
        };
        collect_pages(
            &store,
            pages_root,
            InheritedPage::default(),
            0,
            max_pages,
            &mut active,
            &mut pages,
            &mut page_ref_to_number,
            &mut widget_to_page,
        )?;
        if pages.len() > max_pages as usize {
            return Err(page_limit_with(max_pages));
        }
        Ok(Self {
            digest,
            doc_id,
            size_bytes,
            store,
            catalog_ref: root,
            pages,
            page_ref_to_number,
            widget_to_page,
            parsed_pages: RefCell::new(ParsedPageCache::new(
                DEFAULT_PARSED_PAGE_CACHE_ENTRIES,
                image_cache_bytes,
            )),
            page_parses: Cell::new(0),
            page_cache_hits: Cell::new(0),
            image_decodes: Cell::new(0),
            font_cache: FontCache::with_budget(usize::MAX, font_cache_bytes, max_font_bytes),
            image_cache: RefCell::new(ByteLru::new(image_cache_bytes)),
            header_offset,
            budget: budget.clone(),
            coordinator: None,
        })
    }

    fn object_id(&self, prefix: &str, source_path: &str) -> Result<ObjectId, DocsightError> {
        ObjectId::new(prefix, &self.digest, source_path)
    }

    pub fn with_page_cache_limit(self, max_entries: usize) -> Self {
        self.parsed_pages.borrow_mut().max_entries = max_entries;
        self
    }

    pub fn with_memory_coordinator(mut self, coordinator: Arc<MemoryCoordinator>) -> Self {
        self.coordinator = Some(coordinator);
        self
    }

    pub fn cached_bytes(&self) -> usize {
        self.parsed_pages
            .borrow()
            .current_bytes()
            .saturating_add(self.store.object_streams.borrow().current_bytes())
            .saturating_add(self.font_cache.current_bytes())
            .saturating_add(self.image_cache.borrow().current_bytes())
    }

    pub fn trim_caches_to_fraction(&self, retain_fraction: f64) -> usize {
        let mut freed = self
            .parsed_pages
            .borrow_mut()
            .trim_to_fraction(retain_fraction);
        freed = freed.saturating_add(
            self.store
                .object_streams
                .borrow_mut()
                .trim_to_fraction(retain_fraction),
        );
        freed = freed.saturating_add(self.font_cache.trim_to_fraction(retain_fraction));
        freed = freed.saturating_add(
            self.image_cache
                .borrow_mut()
                .trim_to_fraction(retain_fraction),
        );
        freed
    }

    fn trim_under_pressure(&self) -> usize {
        let Some(coordinator) = &self.coordinator else {
            return 0;
        };
        match coordinator.refresh_and_enforce() {
            PressureLevel::Normal => 0,
            PressureLevel::Moderate => self.trim_caches_to_fraction(0.75),
            PressureLevel::Elevated => self.trim_caches_to_fraction(0.40),
            PressureLevel::Critical => self.trim_caches_to_fraction(0.0),
        }
    }

    pub fn image_cache_stats(&self) -> (usize, usize, u64) {
        let cache = self.image_cache.borrow();
        (cache.len(), cache.current_bytes(), cache.evictions())
    }

    pub fn object_stream_cache_stats(&self) -> (usize, usize, u64) {
        let cache = self.store.object_streams.borrow();
        (cache.len(), cache.current_bytes(), cache.evictions())
    }

    pub fn stats(&self) -> PdfDocumentStats {
        let (image_cache_entries, image_cache_bytes, image_cache_evictions) =
            self.image_cache_stats();
        let (object_stream_cache_entries, object_stream_cache_bytes, object_stream_cache_evictions) =
            self.object_stream_cache_stats();
        PdfDocumentStats {
            page_parses: self.page_parses.get(),
            page_cache_hits: self.page_cache_hits.get(),
            image_decodes: self.image_decodes.get(),
            cached_pages: self.parsed_pages.borrow().len(),
            image_cache_entries,
            image_cache_bytes,
            image_cache_evictions,
            object_stream_cache_entries,
            object_stream_cache_bytes,
            object_stream_cache_evictions,
        }
    }

    fn syntax_warnings(&self) -> Vec<Diagnostic> {
        self.store.xref.normalizations.borrow().iter().map(|record| {
            let origin = match record.origin {
                syntax::SyntaxOrigin::File => "PDF-header-relative byte".to_owned(),
                syntax::SyntaxOrigin::ObjectStream(container) => format!("decoded object stream {container} byte"),
            };
            let object = record.object.map(|reference| format!("{} {} R", reference.number, reference.generation))
                .unwrap_or_else(|| "xref trailer".to_owned());
            Diagnostic::warning(
                "PDF_DICTIONARY_DUPLICATE_NORMALIZED",
                format!("identical /{} entries in {object}, dictionary at {origin} {}, keys at {} and {}", record.key, record.dictionary_offset, record.first_key_offset, record.repeated_key_offset),
                "identical parsed entries were normalized to one dictionary value; the source anomaly is preserved in diagnostics; no conflicting value was selected",
            )
        }).collect()
    }

    pub fn page_count(&self) -> u32 {
        self.pages.len() as u32
    }

    pub fn info(&self) -> Result<PdfInfo, DocsightError> {
        let pages = self
            .pages
            .iter()
            .enumerate()
            .map(|(index, page)| {
                let number = u32::try_from(index + 1).map_err(|_| page_limit())?;
                Ok(PdfPageInfo {
                    number,
                    width_pt: page.transform.width_pt(),
                    height_pt: page.transform.height_pt(),
                })
            })
            .collect::<Result<Vec<_>, DocsightError>>()?;
        Ok(PdfInfo {
            engine: ENGINE_NAME,
            engine_version: ENGINE_VERSION,
            page_count: self.page_count(),
            pages,
        })
    }

    pub fn page(&self, number: u32) -> Result<PdfPage, DocsightError> {
        let parsed = self.parse_page(number, PageParseMode::GeometryAndText)?;
        let projection = self.page_projection(number, &parsed)?;
        Ok(PdfPage {
            number: projection.number,
            width_pt: projection.width_pt,
            height_pt: projection.height_pt,
            spans: projection.spans,
            warnings: projection.warnings,
        })
    }

    pub fn trace_page(&self, number: u32) -> Result<PdfTracePage, DocsightError> {
        let parsed = self.parse_page(number, PageParseMode::GeometryAndText)?;
        let projection = self.page_projection(number, &parsed)?;
        Ok(PdfTracePage {
            number: projection.number,
            width_pt: projection.width_pt,
            height_pt: projection.height_pt,
            spans: projection.spans,
            resources: parsed.trace_resources.clone(),
            operations: parsed
                .commands
                .iter()
                .filter_map(|command| {
                    trace_display_operation(command, &parsed.text_runs, &parsed.arenas.clip_arena)
                        .transpose()
                })
                .collect::<Result<Vec<_>, DocsightError>>()?,
            warnings: projection.warnings,
        })
    }

    pub fn page_layout_info(&self, number: u32) -> Result<PdfPageLayoutInfo, DocsightError> {
        let page = self.page_record(number)?;
        let parsed = self.parse_page(number, PageParseMode::GeometryAndText)?;
        let projection = self.page_projection(number, &parsed)?;
        let font_resources = parsed
            .trace_resources
            .iter()
            .filter(|resource| resource.kind == PdfTraceResourceKind::Font)
            .cloned()
            .collect();
        Ok(PdfPageLayoutInfo {
            page: number,
            width_pt: page.transform.width_pt(),
            height_pt: page.transform.height_pt(),
            media_box: PdfBoxCoords {
                x0: page.media_box.x0,
                y0: page.media_box.y0,
                x1: page.media_box.x1,
                y1: page.media_box.y1,
            },
            crop_box: PdfBoxCoords {
                x0: page.crop_box.x0,
                y0: page.crop_box.y0,
                x1: page.crop_box.x1,
                y1: page.crop_box.y1,
            },
            rotation: page.transform.rotation,
            user_unit: page.transform.user_unit,
            content_stream_count: page.contents.len(),
            font_resources,
            warnings: projection.warnings,
        })
    }

    pub fn svg_page_data(&self, number: u32) -> Result<PdfSvgPageData, DocsightError> {
        let parsed = self.parse_page(number, PageParseMode::FullRender)?;
        let projection = self.page_projection(number, &parsed)?;
        let mut operations = Vec::with_capacity(parsed.commands.len());
        let mut figure_images = Vec::new();
        let mut type3_text_op_indices = Vec::new();
        for command in &parsed.commands {
            let op_index = operations.len();
            if let DisplayCommand::Image { image, .. } = command {
                figure_images.push(image.clone());
            }
            if let DisplayCommand::Text(run_index) = command
                && parsed
                    .text_runs
                    .get(*run_index)
                    .is_some_and(|run| run.type3_rendered)
            {
                type3_text_op_indices.push(op_index);
            }
            if let Some(operation) =
                trace_display_operation(command, &parsed.text_runs, &parsed.arenas.clip_arena)?
            {
                operations.push(operation);
            }
        }
        Ok(PdfSvgPageData {
            trace: PdfTracePage {
                number: projection.number,
                width_pt: projection.width_pt,
                height_pt: projection.height_pt,
                spans: projection.spans,
                resources: parsed.trace_resources.clone(),
                operations,
                warnings: projection.warnings,
            },
            figure_images,
            type3_text_op_indices,
        })
    }

    fn page_projection(
        &self,
        number: u32,
        parsed: &ParsedPage,
    ) -> Result<PageProjection, DocsightError> {
        let spans = parsed
            .text_runs
            .iter()
            .enumerate()
            .map(|(index, run)| self.make_span(number, index, run, parsed.approximated_font))
            .collect::<Result<Vec<_>, DocsightError>>()?;
        let mut warnings = self.syntax_warnings();
        if parsed.approximated_font {
            warnings.push(font_outline_warning(number));
        }
        if parsed.icc_alternate_used {
            warnings.push(icc_alternate_warning(number));
        }
        if parsed.unmapped_text_codes > 0 {
            warnings.push(unmapped_text_warning(number));
        }
        let warning_objects = spans
            .iter()
            .map(|span| (span.id, span.bbox))
            .collect::<Vec<_>>();
        warnings.extend(graphics_state_visual_warnings(
            number,
            parsed,
            &warning_objects,
        )?);
        let page = self.page_record(number)?;
        if parsed.invisible_text_glyphs > 0 {
            warnings.push(invisible_text_warning(
                number,
                parsed.invisible_text_glyphs,
                parsed.total_text_codes,
            ));
        }
        let image_coverage = page_image_coverage_ratio(
            &parsed.commands,
            page.transform.width_pt(),
            page.transform.height_pt(),
        );
        if is_hybrid_scanned_page(
            image_coverage,
            parsed.text_runs.is_empty(),
            parsed.invisible_text_glyphs,
            parsed.visible_non_ws_chars,
        ) {
            warnings.push(hybrid_scanned_warning(
                number,
                image_coverage,
                parsed.invisible_text_glyphs,
                parsed.visible_non_ws_chars,
            ));
        }
        Ok(PageProjection {
            number,
            width_pt: page.transform.width_pt(),
            height_pt: page.transform.height_pt(),
            spans,
            warnings,
        })
    }

    pub fn locate_span(&self, object: &str) -> Result<(u32, Rect), DocsightError> {
        for page_number in 1..=self.page_count() {
            let page = self.page(page_number)?;
            if let Some(span) = page.spans.iter().find(|span| span.id.as_str() == object) {
                return Ok((page_number, span.bbox));
            }
        }
        Err(DocsightError::ObjectNotFound {
            object: object.to_owned(),
        })
    }

    fn page_annotations(
        &self,
        number: u32,
        page: &PageRecord,
        consumed_widgets: &BTreeSet<ObjectRef>,
        annot_ids: &BTreeMap<ObjectRef, ObjectId>,
        ap_annot_texts: &BTreeMap<usize, String>,
    ) -> Result<(Vec<Hyperlink>, Vec<Overlay>), DocsightError> {
        let mut links = Vec::new();
        let mut overlays = Vec::new();
        for (index, value) in page.annotations.iter().enumerate() {
            let annot_ref = match value {
                Value::Ref(reference) => Some(*reference),
                _ => None,
            };
            let dict = match self.store.resolve(value)? {
                Value::Dict(dict) => dict,
                Value::Null => continue,
                _ => return Err(malformed("page annotation must be a dictionary")),
            };
            let subtype = match dict.get("Subtype") {
                Some(Value::Name(name)) => name.clone(),
                _ => return Err(malformed("page annotation has no Subtype name")),
            };
            if subtype == "Widget"
                && annot_ref.is_some_and(|reference| consumed_widgets.contains(&reference))
            {
                continue;
            }
            let bbox = match dict.get("Rect") {
                Some(value) => Some(self.annotation_rect(value, page)?),
                None => None,
            };
            let source_path = format!("pdf::page[{number}]::annot[{index}]");
            if subtype == "Link" {
                let Some(target) = self.link_target(&dict)? else {
                    continue;
                };
                links.push(Hyperlink {
                    id: self.object_id("lnk", &source_path)?,
                    text: String::new(),
                    target: target.target,
                    is_external: target.is_external,
                    page: Some(number),
                    bbox,
                    anchor_path: Some(source_path.clone()),
                    source: SourceSpan::new(source_path),
                });
                continue;
            }
            let contents = self
                .optional_annot_text(&dict, "Contents")?
                .unwrap_or_default();
            let author = self.optional_annot_text(&dict, "T")?;
            let subject = self.optional_annot_text(&dict, "Subj")?;
            let modified = self.optional_annot_text(&dict, "M")?;
            let in_reply_to = self.annotation_in_reply_to(&dict, annot_ids)?;
            let quad_points = self.annotation_quad_points(&dict, page)?;
            if subtype == "Watermark" {
                let text = if !contents.trim().is_empty() {
                    contents
                } else {
                    ap_annot_texts.get(&index).cloned().unwrap_or_default()
                };
                overlays.push(Overlay {
                    id: self.object_id("wmk", &source_path)?,
                    kind: OverlayKind::Watermark,
                    page: number,
                    bbox,
                    text,
                    source: SourceSpan::new(source_path),
                    subtype: Some(subtype),
                    author,
                    subject,
                    modified,
                    in_reply_to,
                    quad_points,
                    confidence: Some(1.0),
                });
            } else {
                overlays.push(Overlay {
                    id: self.object_id("anno", &source_path)?,
                    kind: OverlayKind::Annotation,
                    page: number,
                    bbox,
                    text: contents,
                    source: SourceSpan::new(source_path),
                    subtype: Some(subtype),
                    author,
                    subject,
                    modified,
                    in_reply_to,
                    quad_points,
                    confidence: None,
                });
            }
        }
        Ok((links, overlays))
    }

    fn optional_annot_text(
        &self,
        dict: &BTreeMap<String, Value>,
        key: &str,
    ) -> Result<Option<String>, DocsightError> {
        let Some(value) = dict.get(key) else {
            return Ok(None);
        };
        match self.store.resolve(value)? {
            Value::String(bytes) => Ok(decode_pdf_text_string(&bytes)),
            Value::Null => Ok(None),
            _ => Ok(None),
        }
    }

    fn annotation_in_reply_to(
        &self,
        dict: &BTreeMap<String, Value>,
        annot_ids: &BTreeMap<ObjectRef, ObjectId>,
    ) -> Result<Option<String>, DocsightError> {
        let Some(value) = dict.get("IRT") else {
            return Ok(None);
        };
        match value {
            Value::Ref(reference) => {
                if let Some(id) = annot_ids.get(reference) {
                    return Ok(Some(id.as_str().to_owned()));
                }
                match self.store.resolve(value)? {
                    Value::Dict(_) => Ok(Some(format!(
                        "{} {} R",
                        reference.number, reference.generation
                    ))),
                    Value::Null => Ok(None),
                    _ => Err(malformed("annotation IRT must reference a dictionary")),
                }
            }
            Value::String(bytes) => Ok(decode_pdf_text_string(bytes)),
            Value::Null => Ok(None),
            _ => Err(malformed(
                "annotation IRT must be a dictionary reference or string",
            )),
        }
    }

    fn annotation_quad_points(
        &self,
        dict: &BTreeMap<String, Value>,
        page: &PageRecord,
    ) -> Result<Vec<[[f32; 2]; 4]>, DocsightError> {
        let Some(value) = dict.get("QuadPoints") else {
            return Ok(Vec::new());
        };
        let items = match self.store.resolve(value)? {
            Value::Array(items) => items,
            Value::Null => return Ok(Vec::new()),
            _ => return Err(malformed("annotation QuadPoints must be an array")),
        };
        if !items.len().is_multiple_of(8) {
            return Err(malformed(
                "annotation QuadPoints array length must be a multiple of 8",
            ));
        }
        let mut quads = Vec::with_capacity(items.len() / 8);
        for chunk in items.chunks_exact(8) {
            let mut quad = [[0.0_f32; 2]; 4];
            for (slot, pair) in quad.iter_mut().zip(chunk.chunks_exact(2)) {
                let x = pdf_number(&self.store.resolve(&pair[0])?)?;
                let y = pdf_number(&self.store.resolve(&pair[1])?)?;
                if !x.is_finite() || !y.is_finite() {
                    return Err(malformed("annotation QuadPoints coordinate is not finite"));
                }
                let mapped = page.transform.pdf_to_public(Point { x, y });
                *slot = [mapped.x, mapped.y];
            }
            quads.push(quad);
        }
        Ok(quads)
    }

    fn annotation_rect(&self, value: &Value, page: &PageRecord) -> Result<Rect, DocsightError> {
        let native = parse_box(&self.store, value)?;
        page.transform
            .transform_rect(native.x0, native.y0, native.x1, native.y1)
    }

    fn link_target(
        &self,
        annotation: &BTreeMap<String, Value>,
    ) -> Result<Option<LinkTarget>, DocsightError> {
        if let Some(value) = annotation.get("A") {
            let action = match self.store.resolve(value)? {
                Value::Dict(dict) => dict,
                Value::Null => return Ok(None),
                _ => return Err(malformed("link annotation action must be a dictionary")),
            };
            let kind = match action.get("S") {
                Some(Value::Name(name)) => name.clone(),
                _ => return Err(malformed("link action has no S name")),
            };
            if kind != "URI" {
                return Ok(None);
            }
            let Some(uri) = action.get("URI") else {
                return Ok(None);
            };
            let Value::String(bytes) = self.store.resolve(uri)? else {
                return Err(malformed("link action URI must be a string"));
            };
            return Ok(decode_pdf_text_string(&bytes).map(|target| LinkTarget {
                target,
                is_external: true,
            }));
        }
        let Some(destination) = annotation.get("Dest") else {
            return Ok(None);
        };
        Ok(
            destination_name(&self.store.resolve(destination)?).map(|target| LinkTarget {
                target,
                is_external: false,
            }),
        )
    }

    fn image_xobject_entry(
        &self,
        reference: Option<ObjectRef>,
        stream: &StreamValue,
        mode: PageParseMode,
    ) -> Result<(XObjectEntry, bool), DocsightError> {
        if mode != PageParseMode::FullRender {
            return Ok((self.inspect_image_xobject_metadata(stream)?, false));
        }
        if let Some(reference) = reference
            && let Some(cached) = self.image_cache.borrow_mut().get(&reference).cloned()
        {
            return Ok(cached);
        }
        self.image_decodes
            .set(self.image_decodes.get().saturating_add(1));
        let mut icc_alt = false;
        let entry = self.decode_image_xobject(stream, &mut icc_alt)?;
        if let Some(reference) = reference {
            let entry_bytes = xobject_entry_bytes(&entry);
            self.image_cache
                .borrow_mut()
                .insert(reference, (entry.clone(), icc_alt), entry_bytes);
        }
        Ok((entry, icc_alt))
    }

    fn inspect_image_xobject_metadata(
        &self,
        stream: &StreamValue,
    ) -> Result<XObjectEntry, DocsightError> {
        let dict = &stream.dict;
        match self.resolve_optional_field(dict, "Subtype")? {
            Some(Value::Name(name)) if name == "Image" => {}
            Some(_) => {
                return Err(malformed("XObject resource is neither Form nor Image"));
            }
            None => return Err(malformed("image XObject has no Subtype")),
        }
        let width = self
            .resolve_int_field(dict, "Width")?
            .ok_or_else(|| malformed("image XObject has no Width"))?;
        let height = self
            .resolve_int_field(dict, "Height")?
            .ok_or_else(|| malformed("image XObject has no Height"))?;
        let (width, height) =
            images::check_dimensions_with_limit(width, height, self.budget.max_raster_pixels)?;
        let (filter, parms) = self.parse_final_filter(dict)?;
        match filter.as_str() {
            "JBIG2Decode" => {
                let data = self.store.decode_stream_without_final_filter(stream)?;
                let globals = self.jbig2_globals(&parms)?;
                images::check_jbig2_header(
                    &data,
                    globals.as_deref(),
                    width,
                    height,
                    self.budget.max_raster_pixels.unwrap_or(u64::MAX),
                )?;
            }
            "CCITTFaxDecode" | "CCF" => {
                let settings = self.ccitt_settings(&parms, width, height)?;
                images::check_dimensions_with_limit(
                    i64::from(settings.columns),
                    i64::from(settings.rows),
                    self.budget.max_raster_pixels,
                )?;
            }
            _ => {}
        }
        Ok(XObjectEntry::ImageMetadata { width, height })
    }

    fn resolve_optional_field(
        &self,
        dict: &BTreeMap<String, Value>,
        key: &str,
    ) -> Result<Option<Value>, DocsightError> {
        match dict.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => match self.store.resolve(value)? {
                Value::Null => Ok(None),
                resolved => Ok(Some(resolved)),
            },
        }
    }

    fn resolve_int_field(
        &self,
        dict: &BTreeMap<String, Value>,
        key: &str,
    ) -> Result<Option<i64>, DocsightError> {
        match self.resolve_optional_field(dict, key)? {
            None => Ok(None),
            Some(Value::Int(value)) => Ok(Some(value)),
            Some(_) => Err(malformed(format!("{key} must be an integer"))),
        }
    }

    fn resolve_xobject_entry(
        &self,
        name: &str,
        resources: &Rc<BTreeMap<String, Value>>,
        visited: &BTreeSet<ObjectRef>,
        mode: PageParseMode,
    ) -> Result<Option<(XObjectEntry, bool)>, DocsightError> {
        let Some(value) = resources.get("XObject") else {
            return Ok(None);
        };
        let dictionary = self.store.resolve_dict(value)?;
        let entry = dictionary
            .get(name)
            .ok_or_else(|| malformed(format!("XObject resource {name} is unavailable")))?
            .clone();
        let reference = match entry {
            Value::Ref(reference) => Some(reference),
            _ => None,
        };
        let resolved = self.store.resolve(&entry)?;
        let Value::Stream(stream) = resolved else {
            return Err(malformed(format!(
                "XObject resource {name} does not resolve to a stream"
            )));
        };
        let subtype = match stream.dict.get("Subtype") {
            Some(Value::Name(subtype)) => subtype.as_str(),
            _ => "",
        };
        if subtype != "Form" {
            return Ok(Some(self.image_xobject_entry(reference, &stream, mode)?));
        }
        if let Some(reference) = reference
            && visited.contains(&reference)
        {
            return Ok(Some((XObjectEntry::Recursive, false)));
        }
        if visited.len() >= MAX_FORM_XOBJECT_DEPTH {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF form XObject nesting".to_owned(),
                limit: MAX_FORM_XOBJECT_DEPTH as u64,
            });
        }
        let content = self.store.decode_stream(&stream)?;
        let bbox = match stream.dict.get("BBox") {
            Some(value) => parse_box(&self.store, value)?,
            None => return Err(malformed("form XObject has no valid BBox")),
        };
        let matrix = match stream.dict.get("Matrix") {
            Some(value) => match self.store.resolve(value)? {
                Value::Array(values) if values.len() == 6 => {
                    let mut matrix = [0.0_f32; 6];
                    for (slot, value) in matrix.iter_mut().zip(values.iter()) {
                        *slot = pdf_number(value)?;
                    }
                    matrix
                }
                _ => return Err(malformed("form XObject Matrix must hold six numbers")),
            },
            None => [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        };
        if !matrix.iter().all(|value| value.is_finite()) {
            return Err(malformed("form XObject Matrix is not finite"));
        }
        let nested_resources = match stream.dict.get("Resources") {
            Some(value) => Rc::new(self.store.resolve_dict(value)?),
            None => Rc::clone(resources),
        };
        let fonts = fonts_from_resources(
            &nested_resources,
            |value| self.store.resolve(value),
            |value| match self.store.resolve(value)? {
                Value::Stream(stream) => self.store.decode_stream(&stream),
                _ => Err(malformed("ToUnicode must resolve to a stream")),
            },
            &self.font_cache,
        )?;
        let graphics_states = ext_graphics_states_from_resources(
            &nested_resources,
            |value| self.store.resolve(value),
            |value| match self.store.resolve(value)? {
                Value::Stream(stream) => self.store.decode_stream(&stream),
                _ => Err(malformed("font program must resolve to a stream")),
            },
            &self.font_cache,
        )?;
        Ok(Some((
            XObjectEntry::Form(Rc::new(FormXObject {
                content,
                matrix,
                bbox: [bbox.x0, bbox.y0, bbox.x1, bbox.y1],
                reference,
                raw_resources: nested_resources,
                resources: ContentResources {
                    fonts,
                    ext_graphics_states: graphics_states.states,
                },
            })),
            false,
        )))
    }

    fn parse_final_filter(
        &self,
        dict: &BTreeMap<String, Value>,
    ) -> Result<(String, Value), DocsightError> {
        let filter = self.resolve_optional_field(dict, "Filter")?;
        let parms = self.resolve_optional_field(dict, "DecodeParms")?;
        let names: Vec<String> = match filter {
            None => Vec::new(),
            Some(Value::Name(name)) => vec![name],
            Some(Value::Array(values)) => values
                .into_iter()
                .map(|value| match value {
                    Value::Name(name) => Ok(name),
                    _ => Err(malformed("stream Filter array must contain names")),
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => return Err(malformed("stream Filter must be a name or an array")),
        };
        let parm_list: Vec<Value> = match parms {
            None => vec![Value::Null; names.len()],
            Some(Value::Dict(parm)) if names.len() == 1 => vec![Value::Dict(parm)],
            Some(Value::Dict(_)) => {
                return Err(malformed("DecodeParms must match the Filter chain length"));
            }
            Some(Value::Array(values)) if values.len() == names.len() => values,
            Some(Value::Array(_)) => {
                return Err(malformed("DecodeParms must match the Filter chain length"));
            }
            Some(_) => return Err(malformed("DecodeParms must be a dictionary or an array")),
        };
        if names.iter().skip(1).any(|name| name == "Crypt") {
            return Err(malformed(
                "Crypt filter must be the first filter in a stream",
            ));
        }
        let (name, parm) = if names.len() == 1 && names[0] == "Crypt" {
            (String::new(), Value::Null)
        } else {
            (
                names.last().cloned().unwrap_or_default(),
                parm_list.last().cloned().unwrap_or(Value::Null),
            )
        };
        Ok((name, parm))
    }

    fn resolved_dict(
        &self,
        value: &Value,
        context: &str,
    ) -> Result<BTreeMap<String, Value>, DocsightError> {
        match self.store.resolve(value)? {
            Value::Dict(dict) => Ok(dict),
            Value::Null => Ok(BTreeMap::new()),
            _ => Err(malformed(format!("{context} must be a dictionary"))),
        }
    }

    fn resolved_number_array(
        &self,
        value: &Value,
        expected: usize,
        context: &str,
    ) -> Result<Vec<f32>, DocsightError> {
        let items = match self.store.resolve(value)? {
            Value::Array(items) => items,
            _ => return Err(malformed(format!("{context} must be an array"))),
        };
        let mut numbers = Vec::with_capacity(items.len());
        for item in &items {
            numbers.push(pdf_number(&self.store.resolve(item)?)?);
        }
        if numbers.len() != expected {
            return Err(malformed(format!("{context} must hold {expected} numbers")));
        }
        Ok(numbers)
    }

    fn number_array_or(
        &self,
        dict: &BTreeMap<String, Value>,
        key: &str,
        expected: usize,
        default: &[f32],
    ) -> Result<Vec<f32>, DocsightError> {
        match dict.get(key) {
            None | Some(Value::Null) => Ok(default.to_vec()),
            Some(value) => self.resolved_number_array(value, expected, key),
        }
    }

    fn number_or(
        &self,
        dict: &BTreeMap<String, Value>,
        key: &str,
        default: f32,
    ) -> Result<f32, DocsightError> {
        match dict.get(key) {
            None | Some(Value::Null) => Ok(default),
            Some(value) => pdf_number(&self.store.resolve(value)?),
        }
    }

    fn named_color_space(&self, name: &str) -> Result<ImageColorSpace, DocsightError> {
        match name {
            "DeviceGray" | "G" => Ok(ImageColorSpace::Gray),
            "DeviceRGB" | "RGB" => Ok(ImageColorSpace::Rgb),
            "DeviceCMYK" | "CMYK" => Ok(ImageColorSpace::Cmyk),
            other => Err(images::unsupported_image(format!("color space {other}"))),
        }
    }

    fn image_color_space(
        &self,
        value: &Value,
        icc_alt: &mut bool,
        allow_icc: bool,
    ) -> Result<ImageColorSpace, DocsightError> {
        let mut visited = BTreeSet::new();
        self.image_color_space_inner(value, icc_alt, allow_icc, 0, &mut visited)
    }

    fn image_color_space_inner(
        &self,
        value: &Value,
        icc_alt: &mut bool,
        allow_icc: bool,
        depth: usize,
        visited: &mut BTreeSet<ObjectRef>,
    ) -> Result<ImageColorSpace, DocsightError> {
        const MAX_COLOR_SPACE_DEPTH: usize = 16;
        if depth > MAX_COLOR_SPACE_DEPTH {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF color space nesting depth".to_owned(),
                limit: MAX_COLOR_SPACE_DEPTH as u64,
            });
        }
        match value {
            Value::Ref(reference) => {
                if !visited.insert(*reference) {
                    return Err(malformed("cycle detected in PDF color space"));
                }
                let resolved = self.store.resolve(value)?;
                let result =
                    self.image_color_space_inner(&resolved, icc_alt, allow_icc, depth + 1, visited);
                visited.remove(reference);
                result
            }
            Value::Name(name) => self.named_color_space(name),
            Value::Array(items) => {
                let first = items
                    .first()
                    .ok_or_else(|| malformed("color space array is empty"))?;
                let family = match first {
                    Value::Name(name) => name.clone(),
                    _ => return Err(malformed("color space array must start with a name")),
                };
                match family.as_str() {
                    "DeviceGray" | "G" | "DeviceRGB" | "RGB" | "DeviceCMYK" | "CMYK" => {
                        self.named_color_space(&family)
                    }
                    "Indexed" | "I" => {
                        let base_value = items
                            .get(1)
                            .ok_or_else(|| malformed("Indexed color space has no base"))?;
                        let base = self.image_color_space_inner(
                            base_value,
                            icc_alt,
                            allow_icc,
                            depth + 1,
                            visited,
                        )?;
                        if let ImageColorSpace::Indexed { .. } = base {
                            return Err(images::unsupported_image("nested Indexed color space"));
                        }
                        let high = match items.get(2).map(|value| self.store.resolve(value)) {
                            Some(Ok(Value::Int(value))) if (0..=65_535).contains(&value) => {
                                value as u16
                            }
                            _ => {
                                return Err(malformed(
                                    "Indexed color space high must be a small integer",
                                ));
                            }
                        };
                        let lookup = items
                            .get(3)
                            .ok_or_else(|| malformed("Indexed color space has no lookup"))?;
                        let table = match self.store.resolve(lookup)? {
                            Value::String(bytes) => bytes,
                            Value::Stream(stream) => self.store.decode_stream(&stream)?,
                            _ => {
                                return Err(malformed(
                                    "Indexed color space lookup must be a string or stream",
                                ));
                            }
                        };
                        let required = (usize::from(high) + 1)
                            .checked_mul(base.components())
                            .ok_or_else(|| {
                                images::image_limit_with(
                                    self.budget.max_raster_pixels.unwrap_or(u64::MAX),
                                )
                            })?;
                        if table.len() < required {
                            return Err(images::image_error(
                                "Indexed palette is shorter than its high index",
                            ));
                        }
                        Ok(ImageColorSpace::Indexed {
                            base: Box::new(base),
                            high,
                            table,
                        })
                    }
                    "ICCBased" => {
                        if !allow_icc {
                            return Err(malformed(
                                "ICCBased /Alternate cannot nest another ICCBased color space",
                            ));
                        }
                        let profile_value = items
                            .get(1)
                            .ok_or_else(|| malformed("ICCBased color space has no stream"))?;
                        let profile_ref = match profile_value {
                            Value::Ref(reference) => {
                                if !visited.insert(*reference) {
                                    return Err(malformed("cycle detected in PDF color space"));
                                }
                                Some(*reference)
                            }
                            _ => None,
                        };
                        let result = (|| -> Result<ImageColorSpace, DocsightError> {
                            let Value::Stream(profile_stream) =
                                self.store.resolve(profile_value)?
                            else {
                                return Err(malformed(
                                    "ICCBased color space profile must be a stream",
                                ));
                            };
                            let n = match self.resolve_int_field(&profile_stream.dict, "N")? {
                                Some(n @ (1 | 3 | 4)) => n as usize,
                                _ => {
                                    return Err(malformed("ICCBased /N must be 1, 3, or 4"));
                                }
                            };
                            let profile_bytes = self.store.decode_stream(&profile_stream)?;
                            if let Some(profile) = icc::IccProfile::parse(&profile_bytes, n) {
                                return Ok(ImageColorSpace::IccProfile(Arc::new(profile)));
                            }
                            let Some(alternate_value) =
                                self.resolve_optional_field(&profile_stream.dict, "Alternate")?
                            else {
                                return Err(DocsightError::UnsupportedFeature {
                                    feature: "PDF ICCBased color space without /Alternate"
                                        .to_owned(),
                                });
                            };
                            let alt_target = profile_stream
                                .dict
                                .get("Alternate")
                                .unwrap_or(&alternate_value);
                            let alternate = self.image_color_space_inner(
                                alt_target,
                                icc_alt,
                                false,
                                depth + 1,
                                visited,
                            )?;
                            if matches!(alternate, ImageColorSpace::Indexed { .. }) {
                                return Err(malformed(
                                    "ICCBased /Alternate cannot be an Indexed color space",
                                ));
                            }
                            if alternate.components() != n {
                                return Err(malformed(
                                    "ICCBased /Alternate component count does not match /N",
                                ));
                            }
                            *icc_alt = true;
                            Ok(alternate)
                        })();
                        if let Some(reference) = profile_ref {
                            visited.remove(&reference);
                        }
                        result
                    }
                    "CalGray" => {
                        let dict = match items.get(1) {
                            Some(value) => self.resolved_dict(value, "CalGray parameters")?,
                            None => BTreeMap::new(),
                        };
                        let white =
                            self.number_array_or(&dict, "WhitePoint", 3, &[0.9505, 1.0, 1.089])?;
                        let gamma = self.number_or(&dict, "Gamma", 1.0)?;
                        Ok(ImageColorSpace::CalGray {
                            white: [white[0], white[1], white[2]],
                            gamma,
                        })
                    }
                    "CalRGB" => {
                        let dict = match items.get(1) {
                            Some(value) => self.resolved_dict(value, "CalRGB parameters")?,
                            None => BTreeMap::new(),
                        };
                        let white =
                            self.number_array_or(&dict, "WhitePoint", 3, &[0.9505, 1.0, 1.089])?;
                        let gamma = self.number_array_or(&dict, "Gamma", 3, &[1.0, 1.0, 1.0])?;
                        let matrix = self.number_array_or(
                            &dict,
                            "Matrix",
                            9,
                            &[1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
                        )?;
                        Ok(ImageColorSpace::CalRgb {
                            white: [white[0], white[1], white[2]],
                            gamma: [gamma[0], gamma[1], gamma[2]],
                            matrix: [
                                matrix[0], matrix[1], matrix[2], matrix[3], matrix[4], matrix[5],
                                matrix[6], matrix[7], matrix[8],
                            ],
                        })
                    }
                    "Lab" => {
                        let dict = match items.get(1) {
                            Some(value) => self.resolved_dict(value, "Lab parameters")?,
                            None => BTreeMap::new(),
                        };
                        let white =
                            self.number_array_or(&dict, "WhitePoint", 3, &[0.9642, 1.0, 0.8249])?;
                        let range = self.number_array_or(
                            &dict,
                            "Range",
                            4,
                            &[-100.0, 100.0, -100.0, 100.0],
                        )?;
                        Ok(ImageColorSpace::Lab {
                            white: [white[0], white[1], white[2]],
                            range: [range[0], range[1], range[2], range[3]],
                        })
                    }
                    "Separation" => {
                        if items.len() != 4 {
                            return Err(malformed("Separation color space must have four entries"));
                        }
                        let name = match self.store.resolve(&items[1])? {
                            Value::Name(name) => name,
                            _ => {
                                return Err(malformed("Separation colorant name must be a name"));
                            }
                        };
                        let alternate = self.image_color_space_inner(
                            &items[2],
                            icc_alt,
                            allow_icc,
                            depth + 1,
                            visited,
                        )?;
                        if matches!(alternate, ImageColorSpace::Indexed { .. }) {
                            return Err(malformed("Separation alternateSpace cannot be Indexed"));
                        }
                        let transform = function::PdfFunction::parse(
                            &items[3],
                            &|value| self.store.resolve(value),
                            &|stream| self.store.decode_stream(stream),
                        )?;
                        if transform.input_count() != 1
                            || transform.output_count() != alternate.components()
                        {
                            return Err(malformed(
                                "Separation tintTransform dimensions do not match alternateSpace",
                            ));
                        }
                        Ok(ImageColorSpace::Separation {
                            name,
                            alternate: Box::new(alternate),
                            transform: Box::new(transform),
                        })
                    }
                    "DeviceN" => {
                        if !(4..=5).contains(&items.len()) {
                            return Err(malformed(
                                "DeviceN color space must have four or five entries",
                            ));
                        }
                        let names_value = self.store.resolve(&items[1])?;
                        let Value::Array(raw_names) = names_value else {
                            return Err(malformed("DeviceN names must be an array"));
                        };
                        if raw_names.is_empty() {
                            return Err(malformed("DeviceN names array cannot be empty"));
                        }
                        let mut names = Vec::with_capacity(raw_names.len());
                        for item in &raw_names {
                            match self.store.resolve(item)? {
                                Value::Name(name) => names.push(name),
                                _ => {
                                    return Err(malformed("DeviceN names must contain names"));
                                }
                            }
                        }
                        let alternate = self.image_color_space_inner(
                            &items[2],
                            icc_alt,
                            allow_icc,
                            depth + 1,
                            visited,
                        )?;
                        if matches!(alternate, ImageColorSpace::Indexed { .. }) {
                            return Err(malformed("DeviceN alternateSpace cannot be Indexed"));
                        }
                        let transform = function::PdfFunction::parse(
                            &items[3],
                            &|value| self.store.resolve(value),
                            &|stream| self.store.decode_stream(stream),
                        )?;
                        if transform.input_count() != names.len()
                            || transform.output_count() != alternate.components()
                        {
                            return Err(malformed(
                                "DeviceN tintTransform dimensions do not match names and alternateSpace",
                            ));
                        }
                        Ok(ImageColorSpace::DeviceN {
                            names,
                            alternate: Box::new(alternate),
                            transform: Box::new(transform),
                        })
                    }
                    "N" | "Pattern" => {
                        Err(images::unsupported_image(format!("color space {family}")))
                    }
                    other => Err(images::unsupported_image(format!("color space {other}"))),
                }
            }
            _ => Err(malformed("ColorSpace must be a name or array")),
        }
    }

    fn resolve_named_color_space(
        &self,
        name: &str,
        resources: &BTreeMap<String, Value>,
        allow_unsupported: bool,
    ) -> Result<ColorSpaceResolution, DocsightError> {
        let Some(cs_dict_value) = resources.get("ColorSpace") else {
            return Ok(ColorSpaceResolution::Unsupported);
        };
        let cs_dict = self.store.resolve_dict(cs_dict_value)?;
        let Some(entry) = cs_dict.get(name) else {
            return Ok(ColorSpaceResolution::Unsupported);
        };
        self.resolve_color_space_entry(entry, allow_unsupported)
    }

    fn resolve_color_space_entry(
        &self,
        entry: &Value,
        allow_unsupported: bool,
    ) -> Result<ColorSpaceResolution, DocsightError> {
        let resolved = self.store.resolve(entry)?;
        match &resolved {
            Value::Name(cs_name) if cs_name == "Pattern" => {
                return Ok(ColorSpaceResolution::Pattern(None, false));
            }
            Value::Array(items) if matches!(items.first(), Some(Value::Name(cs_name)) if cs_name == "Pattern") =>
            {
                if items.len() == 1 {
                    return Ok(ColorSpaceResolution::Pattern(None, false));
                }
                if items.len() != 2 {
                    return Ok(ColorSpaceResolution::Unsupported);
                }
                let mut icc_alt = false;
                return match self.image_color_space(&items[1], &mut icc_alt, true) {
                    Ok(base) => Ok(ColorSpaceResolution::Pattern(Some(base), icc_alt)),
                    Err(DocsightError::UnsupportedFeature { .. }) if allow_unsupported => {
                        Ok(ColorSpaceResolution::Unsupported)
                    }
                    Err(error) => Err(error),
                };
            }
            _ => {}
        }
        let mut icc_alt = false;
        match self.image_color_space(entry, &mut icc_alt, true) {
            Ok(space) => Ok(ColorSpaceResolution::Resolved(space, icc_alt)),
            Err(DocsightError::UnsupportedFeature { .. }) if allow_unsupported => {
                Ok(ColorSpaceResolution::Unsupported)
            }
            Err(error) => Err(error),
        }
    }

    fn is_watermark_property_entry(
        &self,
        name: &str,
        resources: &BTreeMap<String, Value>,
    ) -> Result<bool, DocsightError> {
        let Some(props_val) = resources.get("Properties") else {
            return Ok(false);
        };
        let props = self.store.resolve_dict(props_val)?;
        let Some(entry_val) = props.get(name) else {
            return Ok(false);
        };
        let Value::Dict(entry) = self.store.resolve(entry_val)? else {
            return Ok(false);
        };
        Ok(matches!(
            entry.get("Subtype"),
            Some(Value::Name(subtype)) if subtype == "Watermark"
        ))
    }

    fn parse_optional_matrix(
        &self,
        dict: &BTreeMap<String, Value>,
        context: &str,
    ) -> Result<Matrix, DocsightError> {
        let Some(value) = dict.get("Matrix") else {
            return Ok(Matrix::identity());
        };
        let arr = match self.store.resolve(value)? {
            Value::Array(values) if values.len() == 6 => values,
            _ => return Err(malformed(format!("{context} Matrix must hold six numbers"))),
        };
        let mut m = [0.0_f32; 6];
        for (slot, item) in m.iter_mut().zip(arr.iter()) {
            *slot = pdf_number(&self.store.resolve(item)?)?;
        }
        let matrix = Matrix::new(m[0], m[1], m[2], m[3], m[4], m[5]);
        if !matrix.is_finite() {
            return Err(malformed(format!("{context} Matrix is not finite")));
        }
        Ok(matrix)
    }

    fn parse_shading_spec(
        &self,
        dict: &BTreeMap<String, Value>,
        page_icc_alt: &Cell<bool>,
    ) -> Result<Option<ShadingSpec>, DocsightError> {
        let Some(shading_type) = self.resolve_int_field(dict, "ShadingType")? else {
            return Ok(None);
        };
        if !(1..=3).contains(&shading_type) {
            return Ok(None);
        }
        let Some(cs_value) = dict.get("ColorSpace") else {
            return Ok(None);
        };
        let mut icc_alt = false;
        let color_space = self.image_color_space(cs_value, &mut icc_alt, true)?;
        if matches!(color_space, ImageColorSpace::Indexed { .. }) {
            return Ok(None);
        }
        let expected_components = color_space.components();
        let (geometry, domain, extend, expected_inputs) = if shading_type == 1 {
            let domain_vec = match self.number_array_or(dict, "Domain", 4, &[0.0, 1.0, 0.0, 1.0]) {
                Ok(values) => values,
                Err(
                    DocsightError::MalformedDocument { .. }
                    | DocsightError::UnsupportedFeature { .. },
                ) => return Ok(None),
                Err(error) => return Err(error),
            };
            if !domain_vec.iter().all(|v| v.is_finite())
                || domain_vec[0] >= domain_vec[1]
                || domain_vec[2] >= domain_vec[3]
            {
                return Ok(None);
            }
            let matrix = match self.parse_optional_matrix(dict, "shading") {
                Ok(matrix) => matrix,
                Err(
                    DocsightError::MalformedDocument { .. }
                    | DocsightError::UnsupportedFeature { .. },
                ) => return Ok(None),
                Err(error) => return Err(error),
            };
            let Some(inv_matrix) = invert_matrix_f64_values(matrix) else {
                return Ok(None);
            };
            (
                ShadingGeometry::FunctionBased {
                    inv_matrix,
                    domain: [
                        f64::from(domain_vec[0]),
                        f64::from(domain_vec[1]),
                        f64::from(domain_vec[2]),
                        f64::from(domain_vec[3]),
                    ],
                },
                [0.0, 1.0],
                [false, false],
                2_usize,
            )
        } else {
            let Some(coords_val) = dict.get("Coords") else {
                return Ok(None);
            };
            let geometry = if shading_type == 2 {
                let coords = match self.resolved_number_array(coords_val, 4, "Shading Coords") {
                    Ok(values) => values,
                    Err(_) => return Ok(None),
                };
                if !coords.iter().all(|v| v.is_finite()) {
                    return Ok(None);
                }
                ShadingGeometry::Axial {
                    x0: f64::from(coords[0]),
                    y0: f64::from(coords[1]),
                    x1: f64::from(coords[2]),
                    y1: f64::from(coords[3]),
                }
            } else {
                let coords = match self.resolved_number_array(coords_val, 6, "Shading Coords") {
                    Ok(values) => values,
                    Err(_) => return Ok(None),
                };
                if !coords.iter().all(|v| v.is_finite()) || coords[2] < 0.0 || coords[5] < 0.0 {
                    return Ok(None);
                }
                ShadingGeometry::Radial {
                    x0: f64::from(coords[0]),
                    y0: f64::from(coords[1]),
                    r0: f64::from(coords[2]),
                    x1: f64::from(coords[3]),
                    y1: f64::from(coords[4]),
                    r1: f64::from(coords[5]),
                }
            };
            let domain_vec = match self.number_array_or(dict, "Domain", 2, &[0.0, 1.0]) {
                Ok(values) => values,
                Err(_) => return Ok(None),
            };
            if !domain_vec[0].is_finite()
                || !domain_vec[1].is_finite()
                || domain_vec[0] >= domain_vec[1]
            {
                return Ok(None);
            }
            let domain = [f64::from(domain_vec[0]), f64::from(domain_vec[1])];
            let extend = match dict.get("Extend") {
                None | Some(Value::Null) => [false, false],
                Some(value) => match self.store.resolve(value)? {
                    Value::Array(items) if items.len() == 2 => {
                        let e0 = match self.store.resolve(&items[0])? {
                            Value::Bool(flag) => flag,
                            _ => return Ok(None),
                        };
                        let e1 = match self.store.resolve(&items[1])? {
                            Value::Bool(flag) => flag,
                            _ => return Ok(None),
                        };
                        [e0, e1]
                    }
                    _ => return Ok(None),
                },
            };
            (geometry, domain, extend, 1_usize)
        };
        let Some(func_val) = dict.get("Function") else {
            return Ok(None);
        };
        let resolved_func_val = self.store.resolve(func_val)?;
        let function = match resolved_func_val {
            Value::Array(items) => {
                if items.len() != expected_components {
                    return Ok(None);
                }
                let mut funcs = Vec::with_capacity(items.len());
                for item in &items {
                    let func = match function::PdfFunction::parse(
                        item,
                        &|value| self.store.resolve(value),
                        &|stream| self.store.decode_stream(stream),
                    ) {
                        Ok(func) => func,
                        Err(DocsightError::UnsupportedFeature { .. })
                        | Err(DocsightError::MalformedDocument { .. }) => {
                            return Ok(None);
                        }
                        Err(error) => return Err(error),
                    };
                    if func.input_count() != expected_inputs || func.output_count() != 1 {
                        return Ok(None);
                    }
                    funcs.push(func);
                }
                ShadingFunction::Components(funcs)
            }
            _ => {
                let func = match function::PdfFunction::parse(
                    func_val,
                    &|value| self.store.resolve(value),
                    &|stream| self.store.decode_stream(stream),
                ) {
                    Ok(func) => func,
                    Err(DocsightError::UnsupportedFeature { .. })
                    | Err(DocsightError::MalformedDocument { .. }) => {
                        return Ok(None);
                    }
                    Err(error) => return Err(error),
                };
                if func.input_count() != expected_inputs
                    || func.output_count() != expected_components
                {
                    return Ok(None);
                }
                ShadingFunction::Single(func)
            }
        };
        let bbox = match dict.get("BBox") {
            None | Some(Value::Null) => None,
            Some(value) => match parse_box(&self.store, value) {
                Ok(b) => Some([
                    f64::from(b.x0),
                    f64::from(b.y0),
                    f64::from(b.x1),
                    f64::from(b.y1),
                ]),
                Err(_) => return Ok(None),
            },
        };
        let background = match dict.get("Background") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let comps = match self.resolved_number_array(
                    value,
                    expected_components,
                    "Shading Background",
                ) {
                    Ok(values) => values,
                    Err(_) => return Ok(None),
                };
                match color_space_to_rgba(&color_space, &comps) {
                    Ok(rgba) => Some(content::Color {
                        red: rgba[0],
                        green: rgba[1],
                        blue: rgba[2],
                    }),
                    Err(_) => return Ok(None),
                }
            }
        };
        if icc_alt {
            page_icc_alt.set(true);
        }
        Ok(Some(ShadingSpec {
            geometry,
            domain,
            extend,
            function,
            color_space,
            bbox,
            background,
        }))
    }

    fn resolve_shading_entry(
        &self,
        name: &str,
        resources: &BTreeMap<String, Value>,
        arenas: &mut ParseArenas,
        page_icc_alt: &Cell<bool>,
    ) -> Result<ShadingResolution, DocsightError> {
        let Some(shadings_val) = resources.get("Shading") else {
            return Ok(ShadingResolution::Unsupported);
        };
        let shadings = self.store.resolve_dict(shadings_val)?;
        let Some(entry_val) = shadings.get(name) else {
            return Ok(ShadingResolution::Unsupported);
        };
        let dict = match self.store.resolve(entry_val)? {
            Value::Dict(dict) => dict,
            Value::Stream(stream) => stream.dict,
            _ => return Ok(ShadingResolution::Unsupported),
        };
        let Some(spec) = self.parse_shading_spec(&dict, page_icc_alt)? else {
            return Ok(ShadingResolution::Unsupported);
        };
        let id = arenas.shading_arena.push(spec)?;
        Ok(ShadingResolution::Resolved(id))
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_soft_mask_entry(
        &self,
        raw: &RawSoftMask,
        parent_resources: &Rc<BTreeMap<String, Value>>,
        parent_ctm: Matrix,
        inherited_color: &content::InheritedColorState,
        page_transform: PageTransform,
        depth: usize,
        glyph_depth: usize,
        visited: &mut BTreeSet<ObjectRef>,
        visited_type3: &mut BTreeSet<(String, String)>,
        arenas: &mut ParseArenas,
        mode: PageParseMode,
        page_icc_alt: &Cell<bool>,
    ) -> Result<SoftMaskResolution, DocsightError> {
        if depth >= MAX_FORM_XOBJECT_DEPTH {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF soft mask nesting depth".to_owned(),
                limit: MAX_FORM_XOBJECT_DEPTH as u64,
            });
        }
        let group_ref = match raw.group {
            Value::Ref(reference) => {
                if !visited.insert(reference) {
                    return Err(malformed("cycle detected in PDF soft mask group"));
                }
                Some(reference)
            }
            _ => None,
        };
        let result = (|| -> Result<SoftMaskResolution, DocsightError> {
            let Value::Stream(stream) = self.store.resolve(&raw.group)? else {
                return Ok(SoftMaskResolution::Unsupported);
            };
            let subtype = match stream.dict.get("Subtype") {
                Some(Value::Name(name)) => name.as_str(),
                _ => "",
            };
            if subtype != "Form" {
                return Ok(SoftMaskResolution::Unsupported);
            }
            let Some(bbox_val) = stream.dict.get("BBox") else {
                return Ok(SoftMaskResolution::Unsupported);
            };
            let bbox = parse_box(&self.store, bbox_val)?;
            let form_matrix = self.parse_optional_matrix(&stream.dict, "soft mask Form")?;
            let group_dict = match stream.dict.get("Group") {
                Some(value) => match self.store.resolve(value)? {
                    Value::Dict(dict) => Some(dict),
                    Value::Null => None,
                    _ => return Ok(SoftMaskResolution::Unsupported),
                },
                None => None,
            };
            if let Some(group) = &group_dict
                && let Some(Value::Name(s)) = group.get("S")
                && s != "Transparency"
            {
                return Ok(SoftMaskResolution::Unsupported);
            }
            let mut icc_alt = false;
            let group_cs =
                if let Some(cs_val) = group_dict.as_ref().and_then(|group| group.get("CS")) {
                    let cs = self.image_color_space(cs_val, &mut icc_alt, true)?;
                    if icc_alt {
                        page_icc_alt.set(true);
                    }
                    Some(cs)
                } else {
                    None
                };
            let backdrop_rgb = match &raw.backdrop {
                None => [0, 0, 0],
                Some(bc) => {
                    let cs = match group_cs {
                        Some(cs) => cs,
                        None => match bc.len() {
                            1 => ImageColorSpace::Gray,
                            3 => ImageColorSpace::Rgb,
                            4 => ImageColorSpace::Cmyk,
                            _ => return Ok(SoftMaskResolution::Unsupported),
                        },
                    };
                    if matches!(cs, ImageColorSpace::Indexed { .. }) || bc.len() != cs.components()
                    {
                        return Ok(SoftMaskResolution::Unsupported);
                    }
                    let rgba = match color_space_to_rgba(&cs, bc) {
                        Ok(rgba) => rgba,
                        Err(_) => return Ok(SoftMaskResolution::Unsupported),
                    };
                    [rgba[0], rgba[1], rgba[2]]
                }
            };
            let transfer = match &raw.transfer {
                None => None,
                Some(tr_val) => match self.store.resolve(tr_val)? {
                    Value::Name(name) if name == "Identity" => None,
                    Value::Null => None,
                    _ => {
                        let func = match function::PdfFunction::parse(
                            tr_val,
                            &|value| self.store.resolve(value),
                            &|stream| self.store.decode_stream(stream),
                        ) {
                            Ok(func) => func,
                            Err(DocsightError::UnsupportedFeature { .. })
                            | Err(DocsightError::MalformedDocument { .. }) => {
                                return Ok(SoftMaskResolution::Unsupported);
                            }
                            Err(error) => return Err(error),
                        };
                        if func.input_count() != 1 || func.output_count() != 1 {
                            return Ok(SoftMaskResolution::Unsupported);
                        }
                        Some(func)
                    }
                },
            };
            let content_bytes = self.store.decode_stream(&stream)?;
            let nested_resources = match stream.dict.get("Resources") {
                Some(value) => Rc::new(self.store.resolve_dict(value)?),
                None => Rc::clone(parent_resources),
            };
            let fonts = fonts_from_resources(
                &nested_resources,
                |value| self.store.resolve(value),
                |value| match self.store.resolve(value)? {
                    Value::Stream(stream) => self.store.decode_stream(&stream),
                    _ => Err(malformed("ToUnicode must resolve to a stream")),
                },
                &self.font_cache,
            )?;
            let graphics_states = ext_graphics_states_from_resources(
                &nested_resources,
                |value| self.store.resolve(value),
                |value| match self.store.resolve(value)? {
                    Value::Stream(stream) => self.store.decode_stream(&stream),
                    _ => Err(malformed("font program must resolve to a stream")),
                },
                &self.font_cache,
            )?;
            let content_resources = ContentResources {
                fonts,
                ext_graphics_states: graphics_states.states,
            };
            let resolver = PageResolver {
                doc: self,
                mode,
                page_transform,
                page_icc_alt,
            };
            let parsed_group = resolver.parse_with_callbacks(
                &content_bytes,
                page_transform,
                &content_resources,
                &nested_resources,
                NestedContentConfig {
                    initial_ctm: form_matrix.concat(parent_ctm),
                    initial_clip: Some([bbox.x0, bbox.y0, bbox.x1, bbox.y1]),
                    initial_color: None,
                    initial_color_state: Some(inherited_color.clone()),
                    ignore_color_ops: false,
                    depth: depth + 1,
                    glyph_depth,
                },
                visited,
                visited_type3,
                arenas,
            )?;
            if parsed_group.icc_alternate_used {
                page_icc_alt.set(true);
            }
            let id = arenas.soft_mask_arena.push(SoftMaskSpec {
                subtype: raw.subtype,
                commands: parsed_group.commands,
                text_runs: parsed_group.text_runs,
                backdrop_rgb,
                transfer,
            })?;
            Ok(SoftMaskResolution::Resolved(id))
        })();
        if let Some(reference) = group_ref {
            visited.remove(&reference);
        }
        result
    }

    fn parse_shading_pattern_ext_gstate_alpha(
        &self,
        dict: &BTreeMap<String, Value>,
    ) -> Result<Option<f32>, DocsightError> {
        let Some(gs_val) = dict.get("ExtGState") else {
            return Ok(Some(1.0));
        };
        if matches!(gs_val, Value::Null) {
            return Ok(Some(1.0));
        }
        let Value::Dict(gs_dict) = self.store.resolve(gs_val)? else {
            return Ok(None);
        };
        let mut alpha = 1.0_f32;
        for (key, value) in &gs_dict {
            match key.as_str() {
                "Type" => match self.store.resolve(value)? {
                    Value::Name(name) if name == "ExtGState" => {}
                    _ => return Ok(None),
                },
                "ca" => {
                    let value = match pdf_number(&self.store.resolve(value)?) {
                        Ok(v) if v.is_finite() => v.clamp(0.0, 1.0),
                        _ => return Ok(None),
                    };
                    alpha = value;
                }
                "CA" => {
                    let Ok(v) = pdf_number(&self.store.resolve(value)?) else {
                        return Ok(None);
                    };
                    if !v.is_finite() {
                        return Ok(None);
                    }
                }
                "BM" => match self.store.resolve(value)? {
                    Value::Name(name) if name == "Normal" || name == "Compatible" => {}
                    _ => return Ok(None),
                },
                "SMask" => match self.store.resolve(value)? {
                    Value::Name(name) if name == "None" => {}
                    _ => return Ok(None),
                },
                "AIS" | "OP" | "op" | "SA" | "TK" => {
                    if !matches!(self.store.resolve(value)?, Value::Bool(_)) {
                        return Ok(None);
                    }
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(alpha))
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_pattern_entry(
        &self,
        name: &str,
        parent_resources: &Rc<BTreeMap<String, Value>>,
        parent_ctm: Matrix,
        page_transform: PageTransform,
        tint_color: Option<content::Color>,
        depth: usize,
        glyph_depth: usize,
        visited: &mut BTreeSet<ObjectRef>,
        visited_type3: &mut BTreeSet<(String, String)>,
        arenas: &mut ParseArenas,
        mode: PageParseMode,
        page_icc_alt: &Cell<bool>,
    ) -> Result<PatternResolution, DocsightError> {
        let Some(patterns_val) = parent_resources.get("Pattern") else {
            return Ok(PatternResolution::Unsupported);
        };
        let patterns = self.store.resolve_dict(patterns_val)?;
        let Some(entry_val) = patterns.get(name) else {
            return Ok(PatternResolution::Unsupported);
        };
        let pat_ref = match entry_val {
            Value::Ref(reference) => {
                if visited.contains(reference) {
                    return Ok(PatternResolution::Recursive);
                }
                Some(*reference)
            }
            _ => None,
        };
        if depth >= MAX_FORM_XOBJECT_DEPTH {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF tiling pattern nesting depth".to_owned(),
                limit: MAX_FORM_XOBJECT_DEPTH as u64,
            });
        }
        if let Some(reference) = pat_ref {
            visited.insert(reference);
        }
        let result = (|| -> Result<PatternResolution, DocsightError> {
            let resolved_entry = self.store.resolve(entry_val)?;
            let stream = match resolved_entry {
                Value::Dict(dict) => {
                    let Some(pattern_type) = self.resolve_int_field(&dict, "PatternType")? else {
                        return Ok(PatternResolution::Unsupported);
                    };
                    if pattern_type != 2 {
                        return Ok(PatternResolution::Unsupported);
                    }
                    let Some(shading_val) = dict.get("Shading") else {
                        return Ok(PatternResolution::Unsupported);
                    };
                    let shading_dict = match self.store.resolve(shading_val)? {
                        Value::Dict(d) => d,
                        Value::Stream(s) => s.dict,
                        _ => return Ok(PatternResolution::Unsupported),
                    };
                    let Some(shading) = self.parse_shading_spec(&shading_dict, page_icc_alt)?
                    else {
                        return Ok(PatternResolution::Unsupported);
                    };
                    let pat_matrix = match self.parse_optional_matrix(&dict, "shading pattern") {
                        Ok(matrix) => matrix,
                        Err(
                            DocsightError::MalformedDocument { .. }
                            | DocsightError::UnsupportedFeature { .. },
                        ) => return Ok(PatternResolution::Unsupported),
                        Err(error) => return Err(error),
                    };
                    let combined_matrix = pat_matrix.concat(parent_ctm);
                    let Some(inv_matrix) = invert_matrix_f64_values(combined_matrix) else {
                        return Ok(PatternResolution::Unsupported);
                    };
                    let Some(alpha) = self.parse_shading_pattern_ext_gstate_alpha(&dict)? else {
                        return Ok(PatternResolution::Unsupported);
                    };
                    let id = arenas.pattern_arena.push(PatternEntry::Shading(Box::new(
                        ShadingPattern {
                            shading,
                            inv_matrix,
                            page_transform,
                            alpha,
                        },
                    )))?;
                    return Ok(PatternResolution::Resolved(id));
                }
                Value::Stream(stream) => stream,
                _ => return Ok(PatternResolution::Unsupported),
            };
            let Some(pattern_type) = self.resolve_int_field(&stream.dict, "PatternType")? else {
                return Ok(PatternResolution::Unsupported);
            };
            if pattern_type != 1 {
                return Ok(PatternResolution::Unsupported);
            }
            let Some(paint_type) = self.resolve_int_field(&stream.dict, "PaintType")? else {
                return Ok(PatternResolution::Unsupported);
            };
            if paint_type != 1 && paint_type != 2 {
                return Ok(PatternResolution::Unsupported);
            }
            if paint_type == 2 && tint_color.is_none() {
                return Ok(PatternResolution::Unsupported);
            }
            let Some(tiling_type) = self.resolve_int_field(&stream.dict, "TilingType")? else {
                return Ok(PatternResolution::Unsupported);
            };
            if !(1..=3).contains(&tiling_type) {
                return Ok(PatternResolution::Unsupported);
            }
            let Some(bbox_val) = stream.dict.get("BBox") else {
                return Ok(PatternResolution::Unsupported);
            };
            let bbox = parse_box(&self.store, bbox_val)?;
            let bw = f64::from(bbox.x1) - f64::from(bbox.x0);
            let bh = f64::from(bbox.y1) - f64::from(bbox.y0);
            if !bw.is_finite() || !bh.is_finite() || bw <= 0.0 || bh <= 0.0 {
                return Ok(PatternResolution::Unsupported);
            }
            let Some(x_step_val) = self.resolve_optional_field(&stream.dict, "XStep")? else {
                return Ok(PatternResolution::Unsupported);
            };
            let Some(y_step_val) = self.resolve_optional_field(&stream.dict, "YStep")? else {
                return Ok(PatternResolution::Unsupported);
            };
            let x_step = f64::from(pdf_number(&x_step_val)?);
            let y_step = f64::from(pdf_number(&y_step_val)?);
            if !x_step.is_finite()
                || !y_step.is_finite()
                || x_step == 0.0
                || y_step == 0.0
                || x_step.abs() + 1e-4 < bw
                || y_step.abs() + 1e-4 < bh
            {
                return Ok(PatternResolution::Unsupported);
            }
            let pat_matrix = self.parse_optional_matrix(&stream.dict, "tiling pattern")?;
            let combined_matrix = pat_matrix.concat(parent_ctm);
            if combined_matrix.invert().is_none() {
                return Ok(PatternResolution::Unsupported);
            }
            let content_bytes = self.store.decode_stream(&stream)?;
            let nested_resources = match stream.dict.get("Resources") {
                Some(value) => Rc::new(self.store.resolve_dict(value)?),
                None => Rc::clone(parent_resources),
            };
            let fonts = fonts_from_resources(
                &nested_resources,
                |value| self.store.resolve(value),
                |value| match self.store.resolve(value)? {
                    Value::Stream(stream) => self.store.decode_stream(&stream),
                    _ => Err(malformed("ToUnicode must resolve to a stream")),
                },
                &self.font_cache,
            )?;
            let graphics_states = ext_graphics_states_from_resources(
                &nested_resources,
                |value| self.store.resolve(value),
                |value| match self.store.resolve(value)? {
                    Value::Stream(stream) => self.store.decode_stream(&stream),
                    _ => Err(malformed("font program must resolve to a stream")),
                },
                &self.font_cache,
            )?;
            let content_resources = ContentResources {
                fonts,
                ext_graphics_states: graphics_states.states,
            };
            let tile_transform =
                PageTransform::from_box(bbox.x0, bbox.y0, bw as f32, bh as f32, 0, 1.0);
            let resolver = PageResolver {
                doc: self,
                mode,
                page_transform: tile_transform,
                page_icc_alt,
            };
            let parsed_pattern = resolver.parse_with_callbacks(
                &content_bytes,
                tile_transform,
                &content_resources,
                &nested_resources,
                NestedContentConfig {
                    initial_ctm: Matrix::identity(),
                    initial_clip: Some([bbox.x0, bbox.y0, bbox.x1, bbox.y1]),
                    initial_color: if paint_type == 2 { tint_color } else { None },
                    initial_color_state: None,
                    ignore_color_ops: paint_type == 2,
                    depth: depth + 1,
                    glyph_depth,
                },
                visited,
                visited_type3,
                arenas,
            )?;
            if parsed_pattern.icc_alternate_used {
                page_icc_alt.set(true);
            }
            let id = arenas
                .pattern_arena
                .push(PatternEntry::Tiled(TiledPattern {
                    bbox: [
                        f64::from(bbox.x0),
                        f64::from(bbox.y0),
                        f64::from(bbox.x1),
                        f64::from(bbox.y1),
                    ],
                    x_step,
                    y_step,
                    matrix: combined_matrix,
                    page_transform,
                    commands: parsed_pattern.commands,
                    text_runs: parsed_pattern.text_runs,
                }))?;
            Ok(PatternResolution::Resolved(id))
        })();
        if let Some(reference) = pat_ref {
            visited.remove(&reference);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_annotation_appearances(
        &self,
        page: &PageRecord,
        mode: PageParseMode,
        page_icc_alt: &Cell<bool>,
        arenas: &mut ParseArenas,
    ) -> Result<AnnotationAppearances, DocsightError> {
        let mut ap_commands = Vec::new();
        let mut ap_text_runs = Vec::new();
        let mut ap_annot_texts = BTreeMap::new();
        let mut visited = BTreeSet::new();
        let mut visited_type3 = BTreeSet::new();
        let empty_resources = Rc::new(BTreeMap::new());
        for (index, value) in page.annotations.iter().enumerate() {
            let dict = match self.store.resolve(value)? {
                Value::Dict(dict) => dict,
                Value::Null => continue,
                _ => continue,
            };
            let flags = self.resolve_int_field(&dict, "F")?.unwrap_or(0);
            if (flags & 0x02) != 0 || (flags & 0x20) != 0 {
                continue;
            }
            let Some(rect_val) = dict.get("Rect") else {
                continue;
            };
            let rect = parse_box(&self.store, rect_val)?;
            let rect_w = rect.x1 - rect.x0;
            let rect_h = rect.y1 - rect.y0;
            if rect_w <= 0.0 || rect_h <= 0.0 || !rect_w.is_finite() || !rect_h.is_finite() {
                continue;
            }
            let Some(ap_val) = dict.get("AP") else {
                continue;
            };
            let Value::Dict(ap_dict) = self.store.resolve(ap_val)? else {
                continue;
            };
            let Some(normal_val) = ap_dict.get("N") else {
                continue;
            };
            let target_val = match self.store.resolve(normal_val)? {
                Value::Stream(_) => normal_val.clone(),
                Value::Dict(subdict) => {
                    let Some(Value::Name(state_name)) = self.resolve_optional_field(&dict, "AS")?
                    else {
                        continue;
                    };
                    let Some(state_entry) = subdict.get(&state_name) else {
                        continue;
                    };
                    state_entry.clone()
                }
                _ => continue,
            };
            let ap_ref = match target_val {
                Value::Ref(reference) => {
                    if !visited.insert(reference) {
                        return Err(malformed(
                            "cycle detected in PDF annotation appearance stream",
                        ));
                    }
                    Some(reference)
                }
                _ => None,
            };
            let parse_res = (|| -> Result<(), DocsightError> {
                let Value::Stream(stream) = self.store.resolve(&target_val)? else {
                    return Ok(());
                };
                let Some(bbox_val) = stream.dict.get("BBox") else {
                    return Err(malformed("annotation appearance stream has no BBox"));
                };
                let bbox = parse_box(&self.store, bbox_val)?;
                if bbox.x1 <= bbox.x0 || bbox.y1 <= bbox.y0 {
                    return Ok(());
                }
                let form_matrix =
                    self.parse_optional_matrix(&stream.dict, "annotation appearance")?;
                let corners = [
                    form_matrix.transform(bbox.x0, bbox.y0),
                    form_matrix.transform(bbox.x1, bbox.y0),
                    form_matrix.transform(bbox.x1, bbox.y1),
                    form_matrix.transform(bbox.x0, bbox.y1),
                ];
                let tx0 = corners.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
                let ty0 = corners.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
                let tx1 = corners
                    .iter()
                    .map(|p| p.x)
                    .fold(f32::NEG_INFINITY, f32::max);
                let ty1 = corners
                    .iter()
                    .map(|p| p.y)
                    .fold(f32::NEG_INFINITY, f32::max);
                let tw = tx1 - tx0;
                let th = ty1 - ty0;
                if tw <= 1e-6 || th <= 1e-6 || !tw.is_finite() || !th.is_finite() {
                    return Ok(());
                }
                let sx = rect_w / tw;
                let sy = rect_h / th;
                let fit = Matrix::new(sx, 0.0, 0.0, sy, rect.x0 - tx0 * sx, rect.y0 - ty0 * sy);
                let ap_ctm = form_matrix.concat(fit);
                let content_bytes = self.store.decode_stream(&stream)?;
                let nested_resources = match stream.dict.get("Resources") {
                    Some(value) => Rc::new(self.store.resolve_dict(value)?),
                    None => Rc::clone(&empty_resources),
                };
                let fonts = fonts_from_resources(
                    &nested_resources,
                    |value| self.store.resolve(value),
                    |value| match self.store.resolve(value)? {
                        Value::Stream(stream) => self.store.decode_stream(&stream),
                        _ => Err(malformed("ToUnicode must resolve to a stream")),
                    },
                    &self.font_cache,
                )?;
                let graphics_states = ext_graphics_states_from_resources(
                    &nested_resources,
                    |value| self.store.resolve(value),
                    |value| match self.store.resolve(value)? {
                        Value::Stream(stream) => self.store.decode_stream(&stream),
                        _ => Err(malformed("font program must resolve to a stream")),
                    },
                    &self.font_cache,
                )?;
                let content_resources = ContentResources {
                    fonts,
                    ext_graphics_states: graphics_states.states,
                };
                let resolver = PageResolver {
                    doc: self,
                    mode,
                    page_transform: page.transform,
                    page_icc_alt,
                };
                let parsed_ap = resolver.parse_with_callbacks(
                    &content_bytes,
                    page.transform,
                    &content_resources,
                    &nested_resources,
                    NestedContentConfig {
                        initial_ctm: ap_ctm,
                        initial_clip: Some([bbox.x0, bbox.y0, bbox.x1, bbox.y1]),
                        initial_color: None,
                        initial_color_state: None,
                        ignore_color_ops: false,
                        depth: 1,
                        glyph_depth: 0,
                    },
                    &mut visited,
                    &mut visited_type3,
                    arenas,
                )?;
                if parsed_ap.icc_alternate_used {
                    page_icc_alt.set(true);
                }
                let text = parsed_ap
                    .text_runs
                    .iter()
                    .map(|run| run.text.trim())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                if !text.is_empty() {
                    ap_annot_texts.insert(index, text);
                }
                let run_offset = ap_text_runs.len();
                ap_text_runs.extend(parsed_ap.text_runs);
                for command in parsed_ap.commands {
                    let remapped = match command {
                        DisplayCommand::Text(run_idx) => DisplayCommand::Text(run_offset + run_idx),
                        other => other,
                    };
                    ap_commands.push(remapped);
                }
                Ok(())
            })();
            if let Some(reference) = ap_ref {
                visited.remove(&reference);
            }
            parse_res?;
        }
        Ok(AnnotationAppearances {
            commands: ap_commands,
            text_runs: ap_text_runs,
            annot_texts: ap_annot_texts,
        })
    }

    fn image_color_space_field(
        &self,
        dict: &BTreeMap<String, Value>,
        resources: Option<&BTreeMap<String, Value>>,
        icc_alt: &mut bool,
    ) -> Result<Option<ImageColorSpace>, DocsightError> {
        match self.resolve_optional_field(dict, "ColorSpace")? {
            None => Ok(None),
            Some(Value::Name(name))
                if !matches!(
                    name.as_str(),
                    "DeviceGray" | "G" | "DeviceRGB" | "RGB" | "DeviceCMYK" | "CMYK"
                ) =>
            {
                if let Some(resources) = resources {
                    match self.resolve_named_color_space(&name, resources, false)? {
                        ColorSpaceResolution::Resolved(space, used_alt) => {
                            *icc_alt |= used_alt;
                            return Ok(Some(space));
                        }
                        ColorSpaceResolution::Pattern(..) => {
                            return Err(images::unsupported_image("color space Pattern"));
                        }
                        ColorSpaceResolution::Unsupported => {}
                    }
                }
                Ok(Some(self.named_color_space(&name)?))
            }
            Some(value) => Ok(Some(self.image_color_space(&value, icc_alt, true)?)),
        }
    }

    fn inline_image_components(
        &self,
        dict: &BTreeMap<String, Value>,
        resources: &BTreeMap<String, Value>,
    ) -> Result<Option<usize>, DocsightError> {
        let mut icc_alt = false;
        Ok(self
            .image_color_space_field(dict, Some(resources), &mut icc_alt)?
            .map(|space| space.components()))
    }

    fn image_decode_range(
        &self,
        dict: &BTreeMap<String, Value>,
        components: usize,
        default_max: Option<f32>,
    ) -> Result<Vec<images::DecodeRange>, DocsightError> {
        match self.resolve_optional_field(dict, "Decode")? {
            None => {
                let mut ranges = images::default_decode_ranges(components);
                if let Some(max) = default_max
                    && let Some(first) = ranges.first_mut()
                {
                    *first = images::DecodeRange { min: 0.0, max };
                }
                Ok(ranges)
            }
            Some(Value::Array(items)) => {
                let values = images::parse_decode_values(&items)?;
                images::decode_ranges(&values, components)
            }
            Some(_) => Err(malformed("Decode must be an array")),
        }
    }

    fn check_image_memory_fit(
        &self,
        width: u32,
        height: u32,
        bytes_per_pixel: u64,
    ) -> Result<(), DocsightError> {
        let required_bytes = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|pixels| pixels.checked_mul(bytes_per_pixel))
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "PDF decoded image bytes".to_owned(),
                limit: self.budget.max_memory_bytes.unwrap_or(u64::MAX),
            })?;
        if let Some(limit) = self.budget.max_memory_bytes
            && required_bytes > limit
        {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF decoded image bytes".to_owned(),
                limit,
            });
        }
        if let Some(coordinator) = &self.coordinator
            && let Some(snapshot) = coordinator.memory_snapshot()
        {
            let total = snapshot.effective_total_bytes();
            if total > 0 && required_bytes > total {
                return Err(DocsightError::ResourceLimit {
                    resource: "PDF decoded image bytes".to_owned(),
                    limit: total,
                });
            }
        }
        Ok(())
    }

    fn decode_alpha_stream(
        &self,
        mask: &StreamValue,
        width: u32,
        height: u32,
        icc_alt: &mut bool,
    ) -> Result<Vec<u8>, DocsightError> {
        let mask_width = self
            .resolve_int_field(&mask.dict, "Width")?
            .ok_or_else(|| malformed("soft mask has no Width"))?;
        let mask_height = self
            .resolve_int_field(&mask.dict, "Height")?
            .ok_or_else(|| malformed("soft mask has no Height"))?;
        let (mask_width, mask_height) = images::check_dimensions_with_limit(
            mask_width,
            mask_height,
            self.budget.max_raster_pixels,
        )?;
        self.check_image_memory_fit(mask_width, mask_height, 1)?;
        if mask_width != width || mask_height != height {
            return Err(images::image_error(format!(
                "soft mask is {mask_width}x{mask_height}, image is {width}x{height}"
            )));
        }
        if matches!(
            self.resolve_optional_field(&mask.dict, "ImageMask")?,
            Some(Value::Bool(true))
        ) {
            return Err(images::unsupported_image(
                "stencil masks as soft mask sources",
            ));
        }
        let (filter, parms) = self.parse_final_filter(&mask.dict)?;
        let ranges = self.image_decode_range(&mask.dict, 1, None)?;
        match filter.as_str() {
            "DCTDecode" | "DCT" => {
                let jpeg = self.store.decode_stream_without_final_filter(mask)?;
                let decoded = docsight_core::decode_jpeg_luma_with_limit(
                    &jpeg,
                    self.budget.max_raster_pixels,
                )
                .map_err(|error| {
                    images::image_error(format!("soft mask DCTDecode failed: {error}"))
                })?;
                if decoded.width != width || decoded.height != height {
                    return Err(images::image_error(
                        "soft mask JPEG dimensions do not match the image",
                    ));
                }
                let mut alpha = Vec::new();
                alpha
                    .try_reserve_exact(decoded.luma.len())
                    .map_err(|_| images::image_error("soft mask alpha allocation failed"))?;
                for sample in decoded.luma {
                    alpha.push(images::to_byte(ranges[0].apply(u16::from(sample), 255)));
                }
                Ok(alpha)
            }
            "JPXDecode" => {
                let data = self.store.decode_stream_without_final_filter(mask)?;
                let image =
                    images::decode_jpx(&data, self.budget.max_raster_pixels.unwrap_or(u64::MAX))?;
                if image.width != width || image.height != height {
                    return Err(images::image_error(
                        "soft mask JPX dimensions do not match the image",
                    ));
                }
                if image.components != 1 {
                    return Err(images::image_error(
                        "soft mask JPX image must have a single component",
                    ));
                }
                let mut alpha = Vec::with_capacity(image.data.len());
                for sample in image.data {
                    alpha.push(images::to_byte(ranges[0].apply(u16::from(sample), 255)));
                }
                Ok(alpha)
            }
            "JBIG2Decode" => {
                let data = self.store.decode_stream_without_final_filter(mask)?;
                let globals = self.jbig2_globals(&parms)?;
                images::decode_jbig2_alpha(
                    &data,
                    globals.as_deref(),
                    width,
                    height,
                    ranges[0],
                    self.budget.max_raster_pixels.unwrap_or(u64::MAX),
                )
            }
            "CCITTFaxDecode" | "CCF" => {
                let data = self.store.decode_stream_without_final_filter(mask)?;
                let settings = self.ccitt_settings(&parms, width, height)?;
                images::decode_ccitt_alpha(
                    &data,
                    settings,
                    width,
                    height,
                    ranges[0],
                    self.budget.max_raster_pixels.unwrap_or(u64::MAX),
                )
            }
            _ => {
                let space = self.image_color_space_field(&mask.dict, None, icc_alt)?;
                match space {
                    None | Some(ImageColorSpace::Gray) => {}
                    Some(_) => {
                        return Err(images::image_error(
                            "soft mask color space must be DeviceGray",
                        ));
                    }
                }
                let bits = self
                    .resolve_int_field(&mask.dict, "BitsPerComponent")?
                    .unwrap_or(8);
                let bits = u8::try_from(bits)
                    .map_err(|_| malformed("soft mask BitsPerComponent is out of range"))?;
                let reader = self.store.open_decoded_stream_reader_unbounded(mask)?;
                images::decode_gray_samples_to_alpha_streaming(
                    reader,
                    width,
                    height,
                    bits,
                    ranges[0],
                    self.budget.max_raster_pixels.unwrap_or(u64::MAX),
                )
            }
        }
    }

    fn jbig2_globals(&self, parms: &Value) -> Result<Option<Vec<u8>>, DocsightError> {
        let dict = self.resolved_dict(parms, "JBIG2 DecodeParms")?;
        match dict.get("JBIG2Globals") {
            None | Some(Value::Null) => Ok(None),
            Some(value) => match self.store.resolve(value)? {
                Value::Stream(stream) => Ok(Some(self.store.decode_stream(&stream)?)),
                _ => Err(malformed("JBIG2Globals must be a stream")),
            },
        }
    }

    fn ccitt_settings(
        &self,
        parms: &Value,
        width: u32,
        height: u32,
    ) -> Result<hayro_ccitt::DecodeSettings, DocsightError> {
        let dict = self.resolved_dict(parms, "CCITTFaxDecode DecodeParms")?;
        let columns = self
            .resolve_int_field(&dict, "Columns")?
            .unwrap_or(i64::from(width));
        let rows = self
            .resolve_int_field(&dict, "Rows")?
            .unwrap_or(i64::from(height));
        let columns =
            u32::try_from(columns).map_err(|_| malformed("CCITT Columns is out of range"))?;
        let rows = u32::try_from(rows).map_err(|_| malformed("CCITT Rows is out of range"))?;
        if columns != width || rows != height {
            return Err(images::image_error(format!(
                "CCITT Columns/Rows {columns}x{rows} do not match the image {width}x{height}"
            )));
        }
        let damaged = self
            .resolve_int_field(&dict, "DamagedRowsBeforeError")?
            .unwrap_or(0);
        if damaged != 0 {
            return Err(images::unsupported_image("CCITT DamagedRowsBeforeError"));
        }
        let k = self.resolve_int_field(&dict, "K")?.unwrap_or(0);
        let encoding = match k {
            k if k < 0 => hayro_ccitt::EncodingMode::Group4,
            0 => hayro_ccitt::EncodingMode::Group3_1D,
            k => hayro_ccitt::EncodingMode::Group3_2D {
                k: u32::try_from(k).map_err(|_| malformed("CCITT K is out of range"))?,
            },
        };
        Ok(hayro_ccitt::DecodeSettings {
            columns,
            rows,
            end_of_block: self.bool_field(&dict, "EndOfBlock", true)?,
            end_of_line: self.bool_field(&dict, "EndOfLine", false)?,
            rows_are_byte_aligned: self.bool_field(&dict, "EncodedByteAlign", false)?,
            encoding,
            invert_black: self.bool_field(&dict, "BlackIs1", false)?,
        })
    }

    fn bool_field(
        &self,
        dict: &BTreeMap<String, Value>,
        key: &str,
        default: bool,
    ) -> Result<bool, DocsightError> {
        match dict.get(key) {
            None | Some(Value::Null) => Ok(default),
            Some(value) => match self.store.resolve(value)? {
                Value::Bool(value) => Ok(value),
                _ => Err(malformed(format!("{key} must be a boolean"))),
            },
        }
    }

    fn decode_explicit_mask_stream(
        &self,
        mask: &StreamValue,
        target_width: u32,
        target_height: u32,
    ) -> Result<Vec<u8>, DocsightError> {
        let mask_width = self
            .resolve_int_field(&mask.dict, "Width")?
            .ok_or_else(|| malformed("explicit Mask has no Width"))?;
        let mask_height = self
            .resolve_int_field(&mask.dict, "Height")?
            .ok_or_else(|| malformed("explicit Mask has no Height"))?;
        let (mask_width, mask_height) = images::check_dimensions_with_limit(
            mask_width,
            mask_height,
            self.budget.max_raster_pixels,
        )?;
        self.check_image_memory_fit(mask_width, mask_height, 1)?;
        if matches!(
            self.resolve_optional_field(&mask.dict, "ImageMask")?,
            Some(Value::Bool(false))
        ) {
            return Err(malformed("explicit Mask stream must be a stencil mask"));
        }
        if let Some(bits) = self.resolve_int_field(&mask.dict, "BitsPerComponent")?
            && bits != 1
        {
            return Err(malformed("explicit Mask BitsPerComponent must be 1"));
        }
        let ranges = self.image_decode_range(&mask.dict, 1, None)?;
        let (filter, parms) = self.parse_final_filter(&mask.dict)?;
        let max_pixels = self.budget.max_raster_pixels.unwrap_or(u64::MAX);
        let raw_alpha = match filter.as_str() {
            "JBIG2Decode" => {
                let data = self.store.decode_stream_without_final_filter(mask)?;
                let globals = self.jbig2_globals(&parms)?;
                images::decode_jbig2_stencil_alpha(
                    &data,
                    globals.as_deref(),
                    mask_width,
                    mask_height,
                    ranges[0],
                    max_pixels,
                )?
            }
            "CCITTFaxDecode" | "CCF" => {
                let data = self.store.decode_stream_without_final_filter(mask)?;
                let settings = self.ccitt_settings(&parms, mask_width, mask_height)?;
                images::decode_ccitt_stencil_alpha(
                    &data,
                    settings,
                    mask_width,
                    mask_height,
                    ranges[0],
                    max_pixels,
                )?
            }
            "" | "FlateDecode" | "Fl" | "LZWDecode" | "LZW" | "RunLengthDecode" | "RL"
            | "ASCII85Decode" | "A85" | "ASCIIHexDecode" | "AHx" => {
                let reader = self.store.open_decoded_stream_reader_unbounded(mask)?;
                images::decode_stencil_mask_streaming(
                    reader,
                    mask_width,
                    mask_height,
                    ranges[0],
                    max_pixels,
                )?
            }
            other => {
                return Err(images::unsupported_image(format!(
                    "explicit Mask filter {other}"
                )));
            }
        };
        images::scale_mask_alpha(
            &raw_alpha,
            mask_width,
            mask_height,
            target_width,
            target_height,
        )
    }

    fn decode_image_xobject(
        &self,
        stream: &StreamValue,
        icc_alt: &mut bool,
    ) -> Result<XObjectEntry, DocsightError> {
        self.decode_image_from_dict(
            &stream.dict,
            true,
            || self.store.decode_stream_without_final_filter(stream),
            || self.store.open_decoded_stream_reader_unbounded(stream),
            None,
            icc_alt,
        )
    }

    fn decode_inline_image_entry(
        &self,
        dict: &BTreeMap<String, Value>,
        raw_bytes: &[u8],
        resources: &BTreeMap<String, Value>,
    ) -> Result<(XObjectEntry, bool), DocsightError> {
        let mut icc_alt = false;
        let entry = self.decode_image_from_dict(
            dict,
            false,
            || {
                let mut reader = filters::open_decoded_stream_reader(
                    dict,
                    Box::new(std::io::Cursor::new(raw_bytes)),
                    true,
                    None,
                )?;
                filters::read_stream_to_vec(&mut reader)
            },
            || {
                filters::open_decoded_stream_reader(
                    dict,
                    Box::new(std::io::Cursor::new(raw_bytes)),
                    false,
                    None,
                )
            },
            Some(resources),
            &mut icc_alt,
        )?;
        Ok((entry, icc_alt))
    }

    fn decode_image_from_dict<'r>(
        &self,
        dict: &BTreeMap<String, Value>,
        require_subtype: bool,
        read_without_final: impl FnOnce() -> Result<Vec<u8>, DocsightError>,
        open_decoded_reader: impl FnOnce() -> Result<Box<dyn Read + 'r>, DocsightError>,
        resources: Option<&BTreeMap<String, Value>>,
        icc_alt: &mut bool,
    ) -> Result<XObjectEntry, DocsightError> {
        if require_subtype {
            match self.resolve_optional_field(dict, "Subtype")? {
                Some(Value::Name(name)) if name == "Image" => {}
                Some(_) => {
                    return Err(malformed("XObject resource is neither Form nor Image"));
                }
                None => return Err(malformed("image XObject has no Subtype")),
            }
        }
        let is_stencil_mask = matches!(
            self.resolve_optional_field(dict, "ImageMask")?,
            Some(Value::Bool(true))
        );
        let width = self
            .resolve_int_field(dict, "Width")?
            .ok_or_else(|| malformed("image XObject has no Width"))?;
        let height = self
            .resolve_int_field(dict, "Height")?
            .ok_or_else(|| malformed("image XObject has no Height"))?;
        let (width, height) =
            images::check_dimensions_with_limit(width, height, self.budget.max_raster_pixels)?;
        self.check_image_memory_fit(width, height, if is_stencil_mask { 1 } else { 4 })?;
        let smask_alpha = match self.resolve_optional_field(dict, "SMask")? {
            None => None,
            Some(Value::Name(name)) if name == "None" => None,
            Some(Value::Stream(mask)) => {
                Some(self.decode_alpha_stream(&mask, width, height, icc_alt)?)
            }
            Some(_) => return Err(malformed("SMask must be a stream or None")),
        };
        if is_stencil_mask {
            if let Some(bits) = self.resolve_int_field(dict, "BitsPerComponent")?
                && bits != 1
            {
                return Err(malformed("stencil ImageMask BitsPerComponent must be 1"));
            }
            let ranges = self.image_decode_range(dict, 1, None)?;
            let (filter, parms) = self.parse_final_filter(dict)?;
            let max_pixels = self.budget.max_raster_pixels.unwrap_or(u64::MAX);
            let mask_alpha = match filter.as_str() {
                "JBIG2Decode" => {
                    let data = read_without_final()?;
                    let globals = self.jbig2_globals(&parms)?;
                    images::decode_jbig2_stencil_alpha(
                        &data,
                        globals.as_deref(),
                        width,
                        height,
                        ranges[0],
                        max_pixels,
                    )?
                }
                "CCITTFaxDecode" | "CCF" => {
                    let data = read_without_final()?;
                    let settings = self.ccitt_settings(&parms, width, height)?;
                    images::decode_ccitt_stencil_alpha(
                        &data, settings, width, height, ranges[0], max_pixels,
                    )?
                }
                "" | "FlateDecode" | "Fl" | "LZWDecode" | "LZW" | "RunLengthDecode" | "RL"
                | "ASCII85Decode" | "A85" | "ASCIIHexDecode" | "AHx" => {
                    let reader = open_decoded_reader()?;
                    images::decode_stencil_mask_streaming(
                        reader, width, height, ranges[0], max_pixels,
                    )?
                }
                other => {
                    return Err(images::unsupported_image(format!(
                        "stencil ImageMask filter {other}"
                    )));
                }
            };
            let combined =
                combine_alpha(Some(&mask_alpha), smask_alpha.as_deref())?.unwrap_or(mask_alpha);
            return Ok(XObjectEntry::ImageMask {
                width,
                height,
                alpha: std::sync::Arc::new(combined),
            });
        }
        let mut explicit_mask_alpha = None;
        let color_key_values = match self.resolve_optional_field(dict, "Mask")? {
            None => None,
            Some(Value::Stream(mask)) => {
                explicit_mask_alpha = Some(self.decode_explicit_mask_stream(&mask, width, height)?);
                None
            }
            Some(Value::Array(items)) => {
                let mut values = Vec::with_capacity(items.len());
                for item in &items {
                    let Value::Int(value) = self.store.resolve(item)? else {
                        return Err(malformed("Mask color-key ranges must contain integers"));
                    };
                    values.push(
                        u16::try_from(value)
                            .map_err(|_| malformed("Mask color-key sample is out of range"))?,
                    );
                }
                if values.len() % 2 != 0 {
                    return Err(malformed("Mask color-key array must hold pairs"));
                }
                Some(values)
            }
            Some(_) => return Err(malformed("Mask must be a stream or an array")),
        };
        let combined_alpha = combine_alpha(explicit_mask_alpha.as_deref(), smask_alpha.as_deref())?;
        let (filter, parms) = self.parse_final_filter(dict)?;
        match filter.as_str() {
            "DCTDecode" | "DCT" => {
                let jpeg = read_without_final()?;
                let raw =
                    docsight_core::decode_jpeg_raw_with_limit(&jpeg, self.budget.max_raster_pixels)
                        .map_err(|error| {
                            images::image_error(format!("DCTDecode failed: {error}"))
                        })?;
                if raw.width != width || raw.height != height {
                    return Err(images::image_error(format!(
                        "DCTDecode decodes {}x{}, image declares {width}x{height}",
                        raw.width, raw.height
                    )));
                }
                if color_key_values.is_some() {
                    return Err(images::unsupported_image(
                        "color-key masks on DCTDecode images",
                    ));
                }
                let (components, color) = match raw.color {
                    docsight_core::JpegRawColor::Gray => (1_u8, images::CodecColor::Gray),
                    docsight_core::JpegRawColor::Rgb => (3_u8, images::CodecColor::Rgb),
                    docsight_core::JpegRawColor::Cmyk => (4_u8, images::CodecColor::Cmyk),
                };
                if let Some(space) = self.image_color_space_field(dict, resources, icc_alt)?
                    && space.components() != usize::from(components)
                {
                    return Err(images::image_error(
                        "DCTDecode color space does not match the JPEG stream",
                    ));
                }
                let mut codec_image = images::CodecImage {
                    width,
                    height,
                    components,
                    data: raw.samples,
                    alpha: None,
                    color,
                };
                let ranges = self.image_decode_range(dict, usize::from(components), None)?;
                images::apply_decode_to_codec_image(&mut codec_image, &ranges)?;
                let rgba = images::codec_to_rgba(
                    &codec_image,
                    combined_alpha.as_deref(),
                    self.budget.max_raster_pixels.unwrap_or(u64::MAX),
                )?;
                Ok(XObjectEntry::Image(std::sync::Arc::new(
                    images::rgba_to_decoded(width, height, rgba)?,
                )))
            }
            "JPXDecode" => {
                let data = read_without_final()?;
                let mut image =
                    images::decode_jpx(&data, self.budget.max_raster_pixels.unwrap_or(u64::MAX))?;
                if image.width != width || image.height != height {
                    return Err(images::image_error(format!(
                        "JPXDecode decodes {}x{}, image declares {width}x{height}",
                        image.width, image.height
                    )));
                }
                if let Some(space) = self.image_color_space_field(dict, resources, icc_alt)?
                    && space.components() != usize::from(image.components)
                {
                    return Err(images::image_error(
                        "JPXDecode color space does not match the codestream",
                    ));
                }
                if color_key_values.is_some() {
                    return Err(images::unsupported_image(
                        "color-key masks on JPXDecode images",
                    ));
                }
                let ranges = self.image_decode_range(dict, usize::from(image.components), None)?;
                images::apply_decode_to_codec_image(&mut image, &ranges)?;
                let combined = combine_alpha(image.alpha.as_deref(), combined_alpha.as_deref())?;
                let rgba = images::codec_to_rgba(
                    &image,
                    combined.as_deref(),
                    self.budget.max_raster_pixels.unwrap_or(u64::MAX),
                )?;
                Ok(XObjectEntry::Image(std::sync::Arc::new(
                    images::rgba_to_decoded(width, height, rgba)?,
                )))
            }
            "JBIG2Decode" => {
                if let Some(space) = self.image_color_space_field(dict, resources, icc_alt)? {
                    match space {
                        ImageColorSpace::Gray => {}
                        _ => {
                            return Err(images::image_error(
                                "JBIG2Decode color space must be DeviceGray",
                            ));
                        }
                    }
                }
                let data = read_without_final()?;
                let globals = self.jbig2_globals(&parms)?;
                let ranges = self.image_decode_range(dict, 1, None)?;
                let color_key = color_key_values
                    .as_ref()
                    .map(|values| color_key_ranges(values, 1, 1))
                    .transpose()?;
                let rgba = images::decode_jbig2_to_rgba(
                    &data,
                    globals.as_deref(),
                    width,
                    height,
                    images::MonoRgbaParams {
                        ranges: &ranges,
                        alpha: combined_alpha.as_deref(),
                        color_key: color_key.as_deref(),
                    },
                    self.budget.max_raster_pixels.unwrap_or(u64::MAX),
                )?;
                Ok(XObjectEntry::Image(std::sync::Arc::new(
                    images::rgba_to_decoded(width, height, rgba)?,
                )))
            }
            "CCITTFaxDecode" | "CCF" => {
                if let Some(space) = self.image_color_space_field(dict, resources, icc_alt)? {
                    match space {
                        ImageColorSpace::Gray => {}
                        _ => {
                            return Err(images::image_error(
                                "CCITTFaxDecode color space must be DeviceGray",
                            ));
                        }
                    }
                }
                let data = read_without_final()?;
                let settings = self.ccitt_settings(&parms, width, height)?;
                let ranges = self.image_decode_range(dict, 1, None)?;
                let color_key = color_key_values
                    .as_ref()
                    .map(|values| color_key_ranges(values, 1, 1))
                    .transpose()?;
                let rgba = images::decode_ccitt_to_rgba(
                    &data,
                    settings,
                    width,
                    height,
                    images::MonoRgbaParams {
                        ranges: &ranges,
                        alpha: combined_alpha.as_deref(),
                        color_key: color_key.as_deref(),
                    },
                    self.budget.max_raster_pixels.unwrap_or(u64::MAX),
                )?;
                Ok(XObjectEntry::Image(std::sync::Arc::new(
                    images::rgba_to_decoded(width, height, rgba)?,
                )))
            }
            "" | "FlateDecode" | "Fl" | "LZWDecode" | "LZW" | "RunLengthDecode" | "RL"
            | "ASCII85Decode" | "A85" | "ASCIIHexDecode" | "AHx" => {
                let space = self
                    .image_color_space_field(dict, resources, icc_alt)?
                    .ok_or_else(|| malformed("image XObject has no ColorSpace"))?;
                let components = space.components();
                let bits = match self.resolve_int_field(dict, "BitsPerComponent")? {
                    Some(bits) => u8::try_from(bits)
                        .map_err(|_| malformed("BitsPerComponent is out of range"))?,
                    None => {
                        return Err(malformed("image XObject has no BitsPerComponent"));
                    }
                };
                let max_sample = images::sample_max(bits)?;
                let default_max = match &space {
                    ImageColorSpace::Indexed { .. } => Some(f32::from(max_sample)),
                    _ => None,
                };
                let ranges = self.image_decode_range(dict, components, default_max)?;
                let color_key = color_key_values
                    .as_ref()
                    .map(|values| color_key_ranges(values, components, max_sample))
                    .transpose()?;
                let reader = open_decoded_reader()?;
                let rgba = images::decode_samples_to_rgba_streaming(
                    reader,
                    images::SampleStreamSpec {
                        width,
                        height,
                        bits,
                        space: &space,
                        ranges: &ranges,
                        alpha: combined_alpha.as_deref(),
                        color_key: color_key.as_deref(),
                        max_raster_pixels: self.budget.max_raster_pixels.unwrap_or(u64::MAX),
                    },
                )?;
                Ok(XObjectEntry::Image(std::sync::Arc::new(
                    images::rgba_to_decoded(width, height, rgba)?,
                )))
            }
            other => Err(images::unsupported_image(format!("stream filter {other}"))),
        }
    }

    fn document_info(&self) -> Result<DocumentMetadata, DocsightError> {
        let Some(info) = self.store.xref.trailer.get("Info") else {
            return Ok(DocumentMetadata::default());
        };
        let dict = match self.store.resolve(info)? {
            Value::Dict(dict) => dict,
            Value::Null => return Ok(DocumentMetadata::default()),
            _ => return Err(malformed("trailer Info is not a dictionary")),
        };
        let entry = |key: &str| -> Result<Option<String>, DocsightError> {
            let Some(value) = dict.get(key) else {
                return Ok(None);
            };
            match self.store.resolve(value)? {
                Value::String(bytes) => Ok(decode_pdf_text_string(&bytes)),
                Value::Null => Ok(None),
                _ => Ok(None),
            }
        };
        Ok(DocumentMetadata {
            title: entry("Title")?,
            author: entry("Author")?,
            subject: entry("Subject")?,
            producer: entry("Producer")?,
            custom_properties: std::collections::BTreeMap::new(),
        })
    }

    pub fn to_document(&self) -> Result<Document, DocsightError> {
        let catalog = self.store.resolve_dict(&Value::Ref(self.catalog_ref))?;
        let named_dests = semantics::parse_named_destinations(&self.store, &catalog)?;
        let outlines = semantics::parse_outlines(
            &self.store,
            &catalog,
            &self.page_ref_to_number,
            &named_dests,
        )?;
        let page_labels = semantics::parse_page_labels(&self.store, &catalog, self.page_count())?;
        let structure_tree =
            semantics::parse_structure_tree(&self.store, &catalog, &self.page_ref_to_number)?;
        let (form_fields, consumed_widgets) = semantics::parse_form_fields(
            &self.store,
            &catalog,
            &self.pages,
            &self.page_ref_to_number,
            &self.widget_to_page,
        )?;
        let xmp_metadata = self.document_xmp(&catalog)?;
        let attachments = semantics::parse_attachments(&self.store, &catalog, &self.pages)?;
        let annot_ids = self.annotation_id_map()?;

        let mut blocks = Vec::new();
        let mut pages = Vec::new();
        let mut links = Vec::new();
        let mut all_warnings = Vec::new();
        if self.header_offset > 0 {
            all_warnings.push(header_offset_warning(self.header_offset));
        }
        let mut global_reading_order = 0_u32;

        for page_num in 1..=self.page_count() {
            let page_record = self.page_record(page_num)?;
            let page_width = page_record.transform.width_pt();
            let page_height = page_record.transform.height_pt();
            let parsed = self.parse_page(page_num, PageParseMode::GeometryAndText)?;
            if parsed.approximated_font {
                all_warnings.push(font_outline_warning(page_num));
            }
            if parsed.icc_alternate_used {
                all_warnings.push(icc_alternate_warning(page_num));
            }
            if parsed.unmapped_text_codes > 0 {
                all_warnings.push(unmapped_text_warning(page_num));
            }
            if parsed.invisible_text_glyphs > 0 {
                all_warnings.push(invisible_text_warning(
                    page_num,
                    parsed.invisible_text_glyphs,
                    parsed.total_text_codes,
                ));
            }
            let has_images = parsed
                .commands
                .iter()
                .any(|c| matches!(c, DisplayCommand::Image { .. }));
            if parsed.text_runs.is_empty() && has_images {
                all_warnings.push(no_text_layer_warning(page_num));
            }
            let image_coverage =
                page_image_coverage_ratio(&parsed.commands, page_width, page_height);
            if is_hybrid_scanned_page(
                image_coverage,
                parsed.text_runs.is_empty(),
                parsed.invisible_text_glyphs,
                parsed.visible_non_ws_chars,
            ) {
                all_warnings.push(hybrid_scanned_warning(
                    page_num,
                    image_coverage,
                    parsed.invisible_text_glyphs,
                    parsed.visible_non_ws_chars,
                ));
            }
            let reconstructed = reconstruction::reconstruct_page_semantics(
                page_num,
                &self.digest,
                page_width,
                page_height,
                &parsed.text_runs,
                &parsed.commands,
                &mut global_reading_order,
            )?;
            let warning_objects = reconstructed
                .blocks
                .iter()
                .filter_map(|block| block.bbox.map(|bbox| (block.id, bbox)))
                .collect::<Vec<_>>();
            all_warnings.extend(graphics_state_visual_warnings(
                page_num,
                &parsed,
                &warning_objects,
            )?);
            blocks.extend(reconstructed.blocks);

            let (page_links, mut overlays) = self.page_annotations(
                page_num,
                page_record,
                &consumed_widgets,
                &annot_ids,
                &parsed.ap_annot_texts,
            )?;
            let mut artifact_groups: BTreeMap<u32, Vec<&TextRun>> = BTreeMap::new();
            for run in &parsed.text_runs {
                if let Some(group_id) = run.artifact_watermark_group {
                    artifact_groups.entry(group_id).or_default().push(run);
                }
            }
            for (group_id, runs) in artifact_groups {
                let text = runs
                    .iter()
                    .map(|run| run.text.trim())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                let mut x0 = f32::INFINITY;
                let mut y0 = f32::INFINITY;
                let mut x1 = f32::NEG_INFINITY;
                let mut y1 = f32::NEG_INFINITY;
                for run in &runs {
                    x0 = x0.min(run.bbox.x0);
                    y0 = y0.min(run.bbox.y0);
                    x1 = x1.max(run.bbox.x1);
                    y1 = y1.max(run.bbox.y1);
                }
                let bbox = (x0.is_finite() && x1 > x0 && y1 > y0)
                    .then(|| Rect::new(x0, y0, x1, y1).ok())
                    .flatten();
                let source_path = format!("pdf::page[{page_num}]::artifact_watermark[{group_id}]");
                overlays.push(Overlay {
                    id: self.object_id("wmk", &source_path)?,
                    kind: OverlayKind::Watermark,
                    page: page_num,
                    bbox,
                    text,
                    source: SourceSpan::new(source_path),
                    subtype: Some("Artifact/Watermark".to_owned()),
                    author: None,
                    subject: None,
                    modified: None,
                    in_reply_to: None,
                    quad_points: Vec::new(),
                    confidence: Some(0.98),
                });
            }
            for (run_idx, run) in parsed.text_runs.iter().enumerate() {
                if run.artifact_watermark_group.is_some()
                    || run.render_mode == 3
                    || run.text.trim().is_empty()
                    || run.font_size < 28.0
                {
                    continue;
                }
                let raw_angle = run.text_angle_deg.rem_euclid(180.0);
                let angle_from_horiz = raw_angle.min(180.0 - raw_angle);
                let is_diagonal = (15.0..=75.0).contains(&angle_from_horiz);
                let alpha = ((run.argb >> 24) & 0xFF) as f32 / 255.0;
                let is_translucent = alpha < 0.65;
                let r = (run.argb >> 16) & 0xFF;
                let g = (run.argb >> 8) & 0xFF;
                let b = run.argb & 0xFF;
                let max_c = r.max(g).max(b);
                let min_c = r.min(g).min(b);
                let is_light_gray = r >= 165 && g >= 165 && b >= 165 && (max_c - min_c) <= 18;
                if !(is_diagonal || is_translucent || is_light_gray) {
                    continue;
                }
                let overlaps_body =
                    parsed
                        .text_runs
                        .iter()
                        .enumerate()
                        .any(|(other_idx, other)| {
                            other_idx != run_idx
                                && other.artifact_watermark_group.is_none()
                                && other.render_mode != 3
                                && !other.text.trim().is_empty()
                                && other.bbox.intersects(run.bbox)
                                && !((other.baseline_y - run.baseline_y).abs() <= 1.0
                                    && (other.font_size - run.font_size).abs() <= 1.0
                                    && other.argb == run.argb)
                        })
                        || parsed.commands.iter().any(|cmd| match cmd {
                            DisplayCommand::Image { bbox, .. } => bbox.intersects(run.bbox),
                            _ => false,
                        });
                if !overlaps_body {
                    continue;
                }
                let source_path = format!("pdf::page[{page_num}]::inferred_watermark[{run_idx}]");
                let id = self.object_id("wmk", &source_path)?;
                overlays.push(Overlay {
                    id,
                    kind: OverlayKind::Watermark,
                    page: page_num,
                    bbox: Some(run.bbox),
                    text: run.text.trim().to_owned(),
                    source: SourceSpan::new(source_path),
                    subtype: Some("inferred_watermark".to_owned()),
                    author: None,
                    subject: None,
                    modified: None,
                    in_reply_to: None,
                    quad_points: Vec::new(),
                    confidence: Some(0.75),
                });
                all_warnings.push(Diagnostic {
                    code: "PDF_WATERMARK_INFERRED".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "page {page_num} contains text inferred as a watermark overlay"
                    ),
                    effect: "emitted as an inferred watermark overlay with reduced confidence"
                        .to_owned(),
                    object: Some(id),
                    page: Some(page_num),
                    occurrences: None,
                });
            }
            links.extend(page_links);
            pages.push(Page {
                number: page_num,
                width_pt: page_width,
                height_pt: page_height,
                rotation: page_record.transform.rotation,
                user_unit: page_record.transform.user_unit,
                section_index: None,
                block_ids: reconstructed.block_ids,
                continued_block_ids: Vec::new(),
                overlays,
            });
        }

        let metadata = match self.document_info() {
            Ok(metadata) => metadata,
            Err(error @ DocsightError::MalformedDocument { .. }) => {
                all_warnings.push(info_unreadable_warning(&error));
                DocumentMetadata::default()
            }
            Err(error) => return Err(error),
        };
        all_warnings.extend(self.syntax_warnings());
        let document = Document {
            version: IrVersion::current(),
            id: self.doc_id.clone(),
            sha256: self.digest.clone(),
            format: DocumentFormat::Pdf,
            size_bytes: self.size_bytes,
            metadata,
            styles: Vec::new(),
            sections: Vec::new(),
            pages,
            blocks,
            resources: Vec::new(),
            links,
            comments: Vec::new(),
            tracked_changes: docsight_core::TrackedChanges::default(),
            warnings: all_warnings,
            outlines,
            page_labels,
            structure_tree,
            form_fields,
            xmp_metadata,
            attachments,
            bookmarks: Vec::new(),
            font_table: Vec::new(),
            custom_xml_parts: Vec::new(),
        };
        validate_canonical(&document)?;
        Ok(document)
    }

    fn document_xmp(
        &self,
        catalog: &BTreeMap<String, Value>,
    ) -> Result<Option<docsight_core::XmpMetadata>, DocsightError> {
        let Some(metadata_value) = catalog.get("Metadata") else {
            return Ok(None);
        };
        match self.store.resolve(metadata_value)? {
            Value::Null => Ok(None),
            Value::Stream(stream) => {
                let bytes = self.store.decode_stream(&stream)?;
                xmp::parse_xmp(&bytes)
            }
            _ => Err(malformed("Catalog Metadata must resolve to a stream")),
        }
    }

    fn annotation_id_map(&self) -> Result<BTreeMap<ObjectRef, ObjectId>, DocsightError> {
        let mut map = BTreeMap::new();
        for (page_index, page) in self.pages.iter().enumerate() {
            let number = u32::try_from(page_index + 1).map_err(|_| page_limit())?;
            for (index, value) in page.annotations.iter().enumerate() {
                if let Value::Ref(reference) = value {
                    let source_path = format!("pdf::page[{number}]::annot[{index}]");
                    map.insert(*reference, self.object_id("anno", &source_path)?);
                }
            }
        }
        Ok(map)
    }

    pub fn glyph_coverage(&self) -> Result<f32, DocsightError> {
        let mut total = 0_u64;
        let mut unmapped = 0_u64;
        for number in 1..=self.page_count() {
            let parsed = self.parse_page(number, PageParseMode::GeometryAndText)?;
            total = total.saturating_add(parsed.total_text_codes);
            unmapped = unmapped.saturating_add(parsed.unmapped_text_codes);
        }
        if total == 0 || unmapped == 0 {
            return Ok(1.0);
        }
        Ok(total.saturating_sub(unmapped) as f32 / total as f32)
    }

    pub fn rasterize(
        &self,
        number: u32,
        dpi: u16,
        bbox: Option<Rect>,
    ) -> Result<RasterizedPage, DocsightError> {
        self.rasterize_with_output(number, dpi, bbox, true)
    }

    pub fn prepare_page_render(
        &self,
        number: u32,
        dpi: u16,
        bbox: Option<Rect>,
    ) -> Result<PreparedPdfPage, DocsightError> {
        let _ = self.trim_under_pressure();
        if dpi < MIN_DPI {
            return Err(DocsightError::InvalidArgument {
                message: format!("DPI must be at least {MIN_DPI}"),
            });
        }
        let page = self.page_record(number)?;
        let public_page = Rect::new(
            0.0,
            0.0,
            page.transform.width_pt(),
            page.transform.height_pt(),
        )?;
        let target = match bbox {
            Some(bbox) => bbox,
            None => public_page,
        };
        if target.x0 < public_page.x0
            || target.y0 < public_page.y0
            || target.x1 > public_page.x1
            || target.y1 > public_page.y1
        {
            return Err(DocsightError::InvalidArgument {
                message: "crop rectangle must be fully inside the PDF page".to_owned(),
            });
        }
        let scale = f32::from(dpi) / 72.0;
        let width_f = (target.width() * scale).ceil();
        let height_f = (target.height() * scale).ceil();
        if !width_f.is_finite()
            || width_f <= 0.0
            || width_f > u32::MAX as f32
            || !height_f.is_finite()
            || height_f <= 0.0
            || height_f > u32::MAX as f32
        {
            return Err(DocsightError::InvalidArgument {
                message: "raster dimensions are outside the supported range".to_owned(),
            });
        }
        let width_px = width_f as u32;
        let height_px = height_f as u32;
        let max_raster_pixels = self.budget.max_raster_pixels.unwrap_or(u64::MAX);
        let glyph_cache_bytes = self.budget.glyph_cache_bytes.unwrap_or(usize::MAX);
        let pixels = u64::from(width_px)
            .checked_mul(u64::from(height_px))
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "raster pixels".to_owned(),
                limit: max_raster_pixels,
            })?;
        if let Some(limit) = self.budget.max_raster_pixels
            && pixels > limit
        {
            return Err(DocsightError::ResourceLimit {
                resource: "raster pixels".to_owned(),
                limit,
            });
        }
        let parsed = self.parse_page(number, PageParseMode::FullRender)?;
        let mut warnings = self.syntax_warnings();
        if parsed.approximated_font {
            warnings.push(font_outline_warning(number));
        }
        if parsed.icc_alternate_used {
            warnings.push(icc_alternate_warning(number));
        }
        if parsed.unmapped_text_codes > 0 {
            warnings.push(unmapped_text_warning(number));
        }
        warnings.extend(graphics_state_visual_warnings(number, &parsed, &[])?);
        Ok(PreparedPdfPage {
            page_number: number,
            public_page,
            target,
            dpi,
            width_px,
            height_px,
            warnings,
            parsed,
            max_raster_pixels,
            glyph_cache_bytes,
        })
    }

    pub fn rasterize_to_png_writer<W: std::io::Write>(
        &self,
        number: u32,
        dpi: u16,
        bbox: Option<Rect>,
        writer: W,
    ) -> Result<(u32, u32, Rect, Vec<Diagnostic>, W), DocsightError> {
        let prepared = self.prepare_page_render(number, dpi, bbox)?;
        let (width_px, height_px, writer) = raster::rasterize_to_png_writer_with_budget(
            &prepared.parsed.commands,
            &prepared.parsed.text_runs,
            &prepared.parsed.ap_commands,
            &prepared.parsed.ap_text_runs,
            &prepared.parsed.arenas.clip_arena,
            &prepared.parsed.arenas.outline_arena,
            &prepared.parsed.arenas.shading_arena,
            &prepared.parsed.arenas.pattern_arena,
            &prepared.parsed.arenas.soft_mask_arena,
            prepared.public_page,
            prepared.target,
            dpi,
            self.budget.max_raster_pixels.unwrap_or(u64::MAX),
            self.budget.glyph_cache_bytes.unwrap_or(usize::MAX),
            raster::DEFAULT_BAND_HEIGHT,
            writer,
        )?;
        Ok((
            width_px,
            height_px,
            prepared.target,
            prepared.warnings,
            writer,
        ))
    }

    pub fn rasterize_with_output(
        &self,
        number: u32,
        dpi: u16,
        bbox: Option<Rect>,
        emit_png: bool,
    ) -> Result<RasterizedPage, DocsightError> {
        if dpi < MIN_DPI {
            return Err(DocsightError::InvalidArgument {
                message: format!("DPI must be at least {MIN_DPI}"),
            });
        }
        let page = self.page_record(number)?;
        let public_page = Rect::new(
            0.0,
            0.0,
            page.transform.width_pt(),
            page.transform.height_pt(),
        )?;
        let target = match bbox {
            Some(bbox) => bbox,
            None => public_page,
        };
        let parsed = self.parse_page(number, PageParseMode::FullRender)?;
        let mut warnings = self.syntax_warnings();
        if parsed.approximated_font {
            warnings.push(font_outline_warning(number));
        }
        if parsed.icc_alternate_used {
            warnings.push(icc_alternate_warning(number));
        }
        if parsed.unmapped_text_codes > 0 {
            warnings.push(unmapped_text_warning(number));
        }
        warnings.extend(graphics_state_visual_warnings(number, &parsed, &[])?);
        let raster = raster::rasterize_with_budget(
            &parsed.commands,
            &parsed.text_runs,
            &parsed.ap_commands,
            &parsed.ap_text_runs,
            &parsed.arenas.clip_arena,
            &parsed.arenas.outline_arena,
            &parsed.arenas.shading_arena,
            &parsed.arenas.pattern_arena,
            &parsed.arenas.soft_mask_arena,
            public_page,
            target,
            dpi,
            emit_png,
            self.budget.max_raster_pixels.unwrap_or(u64::MAX),
            self.budget.glyph_cache_bytes.unwrap_or(usize::MAX),
        )?;
        Ok(RasterizedPage {
            page: number,
            dpi,
            bbox: target,
            width_px: raster.width,
            height_px: raster.height,
            png: raster.png,
            pixels: raster.pixels,
            warnings,
        })
    }

    fn parse_page(
        &self,
        number: u32,
        mode: PageParseMode,
    ) -> Result<Rc<ParsedPage>, DocsightError> {
        let _ = self.trim_under_pressure();
        let page = self.page_record(number)?;
        if let Some(cached) = self
            .parsed_pages
            .borrow_mut()
            .get_if_satisfies(number, mode)
        {
            self.page_cache_hits
                .set(self.page_cache_hits.get().saturating_add(1));
            return Ok(cached);
        }
        if mode == PageParseMode::MetadataOnly {
            self.page_parses
                .set(self.page_parses.get().saturating_add(1));
            let parsed = Rc::new(ParsedPage {
                commands: Vec::new(),
                text_runs: Vec::new(),
                ap_commands: Vec::new(),
                ap_text_runs: Vec::new(),
                ap_annot_texts: BTreeMap::new(),
                arenas: ParseArenas::default(),
                approximated_font: false,
                icc_alternate_used: false,
                total_text_codes: 0,
                unmapped_text_codes: 0,
                invisible_text_glyphs: 0,
                visible_non_ws_chars: 0,
                page_visual_issues: Vec::new(),
                trace_resources: Vec::new(),
            });
            self.parsed_pages
                .borrow_mut()
                .insert(number, mode, Rc::clone(&parsed));
            return Ok(parsed);
        }
        self.page_parses
            .set(self.page_parses.get().saturating_add(1));
        let resources = match page.resources.as_ref() {
            Some(value) => self.store.resolve_dict(value)?,
            None if page.contents.is_empty() => BTreeMap::new(),
            None => {
                return Err(malformed(format!(
                    "page {number} has no Resources dictionary"
                )));
            }
        };
        let fonts = fonts_from_resources(
            &resources,
            |value| self.store.resolve(value),
            |value| {
                let value = self.store.resolve(value)?;
                match value {
                    Value::Stream(stream) => self.store.decode_stream(&stream),
                    _ => Err(malformed("ToUnicode must resolve to a stream")),
                }
            },
            &self.font_cache,
        )?;
        let graphics_states = ext_graphics_states_from_resources(
            &resources,
            |value| self.store.resolve(value),
            |value| {
                let value = self.store.resolve(value)?;
                match value {
                    Value::Stream(stream) => self.store.decode_stream(&stream),
                    _ => Err(malformed("font program must resolve to a stream")),
                }
            },
            &self.font_cache,
        )?;
        let content = self.read_content_streams(&page.contents)?;
        let raw_resources = Rc::new(resources);
        let content_resources = ContentResources {
            fonts,
            ext_graphics_states: graphics_states.states,
        };
        let page_icc_alt = Cell::new(false);
        let resolver = PageResolver {
            doc: self,
            mode,
            page_transform: page.transform,
            page_icc_alt: &page_icc_alt,
        };
        let mut parsed = resolver
            .parse_top_level(
                &content.bytes,
                page.transform,
                &content_resources,
                &raw_resources,
            )
            .map_err(|error| match error {
                ContentError::Resolver(error) => error,
                ContentError::Parse(error) => {
                    let mut location = ErrorLocation {
                        page: Some(number),
                        ..ErrorLocation::default()
                    };
                    if let Some(error_location) = error.error_location()
                        && let Some(offset) = error_location.offset
                    {
                        let stream_location = content.location(offset);
                        location.object = stream_location.object;
                        location.offset = stream_location.offset;
                    }
                    error.with_error_location(location)
                }
            })?;
        let appearances =
            self.parse_annotation_appearances(page, mode, &page_icc_alt, &mut parsed.arenas)?;
        let trace_resources = trace_resources(
            &content_resources.fonts,
            &parsed.used_xobjects,
            &content_resources.ext_graphics_states,
        );
        let parsed = Rc::new(ParsedPage {
            commands: parsed.commands,
            text_runs: parsed.text_runs,
            ap_commands: appearances.commands,
            ap_text_runs: appearances.text_runs,
            ap_annot_texts: appearances.annot_texts,
            arenas: parsed.arenas,
            approximated_font: parsed.approximated_font,
            icc_alternate_used: parsed.icc_alternate_used || page_icc_alt.get(),
            page_visual_issues: parsed.page_visual_issues,
            total_text_codes: parsed.total_text_codes,
            unmapped_text_codes: parsed.unmapped_text_codes,
            invisible_text_glyphs: parsed.invisible_text_glyphs,
            visible_non_ws_chars: parsed.visible_non_ws_chars,
            trace_resources,
        });
        self.parsed_pages
            .borrow_mut()
            .insert(number, mode, Rc::clone(&parsed));
        Ok(parsed)
    }

    fn read_content_streams(&self, contents: &[Value]) -> Result<ContentStreams, DocsightError> {
        let mut combined = Vec::new();
        let mut segments = Vec::new();
        for (index, value) in contents.iter().enumerate() {
            let object = match value {
                Value::Ref(reference) => {
                    format!("{} {} R", reference.number, reference.generation)
                }
                _ => format!("contents[{index}]"),
            };
            let value = self.store.resolve(value)?;
            let stream = match value {
                Value::Stream(stream) => stream,
                _ => return Err(malformed("Contents must resolve to a stream")),
            };
            let data = self.store.decode_stream(&stream)?;
            let projected = combined
                .len()
                .checked_add(data.len())
                .and_then(|length| length.checked_add(1))
                .ok_or_else(|| content_limit(u64::MAX))?;
            if let Some(limit) = self.store.max_decoded_stream_bytes
                && projected as u64 > limit
            {
                return Err(content_limit(limit));
            }
            combined
                .try_reserve(data.len().saturating_add(1))
                .map_err(|_| content_limit(projected as u64))?;
            let start = combined.len() as u64;
            combined.extend_from_slice(&data);
            combined.push(b'\n');
            segments.push(ContentSegment {
                start,
                end: combined.len() as u64,
                object,
            });
        }
        Ok(ContentStreams {
            bytes: combined,
            segments,
        })
    }

    fn page_record(&self, number: u32) -> Result<&PageRecord, DocsightError> {
        let zero_based = number
            .checked_sub(1)
            .ok_or_else(|| DocsightError::ObjectNotFound {
                object: format!("page {number}"),
            })?;
        let index = usize::try_from(zero_based).map_err(|_| DocsightError::ObjectNotFound {
            object: format!("page {number}"),
        })?;
        self.pages
            .get(index)
            .ok_or_else(|| DocsightError::ObjectNotFound {
                object: format!("page {number}"),
            })
    }

    fn make_span(
        &self,
        page: u32,
        index: usize,
        run: &TextRun,
        approximated: bool,
    ) -> Result<PdfTextSpan, DocsightError> {
        let ordinal = u32::try_from(index + 1).map_err(|_| DocsightError::ResourceLimit {
            resource: format!("text spans on PDF page {page}"),
            limit: u64::from(u32::MAX),
        })?;
        let source_path = format!("/pdf/page[{page}]/content/span[{ordinal}]");
        Ok(PdfTextSpan {
            id: self.object_id("span", &source_path)?,
            text: run.text.clone(),
            bbox: run.bbox,
            reading_order: ordinal,
            font_size_pt: run.font_size,
            font_name: run.font_name.clone(),
            baseline_y_pt: run.baseline_y,
            argb: run.argb,
            bold: run.bold,
            clipped: !run.clips.is_empty(),
            synthetic: false,
            confidence: if approximated { 0.75 } else { 1.0 },
            source: SourceSpan::with_range(source_path, run.source_offset, run.source_length),
        })
    }
}

struct PageProjection {
    number: u32,
    width_pt: f32,
    height_pt: f32,
    spans: Vec<PdfTextSpan>,
    warnings: Vec<Diagnostic>,
}

struct PageResolver<'a> {
    doc: &'a PdfDocument,
    mode: PageParseMode,
    page_transform: PageTransform,
    page_icc_alt: &'a Cell<bool>,
}

impl<'a> PageResolver<'a> {
    fn parse_top_level(
        &self,
        bytes: &[u8],
        page_transform: PageTransform,
        resources: &ContentResources,
        raw_resources: &Rc<BTreeMap<String, Value>>,
    ) -> Result<content::ParsedContent, ContentError> {
        let resolve_xobject = |name: &str,
                               scope: &Rc<BTreeMap<String, Value>>,
                               visited: &BTreeSet<ObjectRef>|
         -> Result<Option<XObjectEntry>, DocsightError> {
            match self
                .doc
                .resolve_xobject_entry(name, scope, visited, self.mode)?
            {
                Some((entry, used_alt)) => {
                    if used_alt {
                        self.page_icc_alt.set(true);
                    }
                    Ok(Some(entry))
                }
                None => Ok(None),
            }
        };
        let resolve_color_space = |name: &str, scope: &Rc<BTreeMap<String, Value>>| {
            self.doc
                .resolve_named_color_space(name, scope, self.mode != PageParseMode::FullRender)
        };
        let resolve_soft_mask = |raw: &RawSoftMask,
                                 scope: &Rc<BTreeMap<String, Value>>,
                                 parent_ctm: Matrix,
                                 inherited_color: &content::InheritedColorState,
                                 transform: PageTransform,
                                 depth: usize,
                                 glyph_depth: usize,
                                 visited: &mut BTreeSet<ObjectRef>,
                                 visited_type3: &mut BTreeSet<(String, String)>,
                                 arenas: &mut ParseArenas| {
            self.doc.resolve_soft_mask_entry(
                raw,
                scope,
                parent_ctm,
                inherited_color,
                transform,
                depth,
                glyph_depth,
                visited,
                visited_type3,
                arenas,
                self.mode,
                self.page_icc_alt,
            )
        };
        let resolve_shading =
            |name: &str, scope: &Rc<BTreeMap<String, Value>>, arenas: &mut ParseArenas| {
                self.doc
                    .resolve_shading_entry(name, scope, arenas, self.page_icc_alt)
            };
        let resolve_pattern = |name: &str,
                               scope: &Rc<BTreeMap<String, Value>>,
                               parent_ctm: Matrix,
                               tint_color: Option<content::Color>,
                               depth: usize,
                               glyph_depth: usize,
                               visited: &mut BTreeSet<ObjectRef>,
                               visited_type3: &mut BTreeSet<(String, String)>,
                               arenas: &mut ParseArenas| {
            self.doc.resolve_pattern_entry(
                name,
                scope,
                parent_ctm,
                self.page_transform,
                tint_color,
                depth,
                glyph_depth,
                visited,
                visited_type3,
                arenas,
                self.mode,
                self.page_icc_alt,
            )
        };
        let is_watermark_property = |name: &str, scope: &Rc<BTreeMap<String, Value>>| {
            self.doc.is_watermark_property_entry(name, scope)
        };
        let decode_inline_image =
            |dict: &BTreeMap<String, Value>,
             raw_bytes: &[u8],
             scope: &Rc<BTreeMap<String, Value>>| {
                self.doc.decode_inline_image_entry(dict, raw_bytes, scope)
            };
        let inline_image_components =
            |dict: &BTreeMap<String, Value>, scope: &Rc<BTreeMap<String, Value>>| {
                self.doc.inline_image_components(dict, scope)
            };
        let callbacks = ContentCallbacks {
            resolve_xobject: &resolve_xobject,
            resolve_color_space: &resolve_color_space,
            resolve_soft_mask: &resolve_soft_mask,
            resolve_shading: &resolve_shading,
            resolve_pattern: &resolve_pattern,
            is_watermark_property: &is_watermark_property,
            decode_inline_image: &decode_inline_image,
            inline_image_components: &inline_image_components,
        };
        parse_content(bytes, page_transform, resources, raw_resources, &callbacks)
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_with_callbacks(
        &self,
        bytes: &[u8],
        page_transform: PageTransform,
        resources: &ContentResources,
        raw_resources: &Rc<BTreeMap<String, Value>>,
        config: NestedContentConfig,
        visited: &mut BTreeSet<ObjectRef>,
        visited_type3: &mut BTreeSet<(String, String)>,
        arenas: &mut ParseArenas,
    ) -> Result<content::ParsedContent, DocsightError> {
        let resolve_xobject = |name: &str,
                               scope: &Rc<BTreeMap<String, Value>>,
                               visited_set: &BTreeSet<ObjectRef>|
         -> Result<Option<XObjectEntry>, DocsightError> {
            match self
                .doc
                .resolve_xobject_entry(name, scope, visited_set, self.mode)?
            {
                Some((entry, used_alt)) => {
                    if used_alt {
                        self.page_icc_alt.set(true);
                    }
                    Ok(Some(entry))
                }
                None => Ok(None),
            }
        };
        let resolve_color_space = |name: &str, scope: &Rc<BTreeMap<String, Value>>| {
            self.doc
                .resolve_named_color_space(name, scope, self.mode != PageParseMode::FullRender)
        };
        let resolve_soft_mask = |raw: &RawSoftMask,
                                 scope: &Rc<BTreeMap<String, Value>>,
                                 parent_ctm: Matrix,
                                 inherited_color: &content::InheritedColorState,
                                 transform: PageTransform,
                                 depth: usize,
                                 glyph_depth: usize,
                                 nested_visited: &mut BTreeSet<ObjectRef>,
                                 nested_visited_type3: &mut BTreeSet<(String, String)>,
                                 nested_arenas: &mut ParseArenas| {
            self.doc.resolve_soft_mask_entry(
                raw,
                scope,
                parent_ctm,
                inherited_color,
                transform,
                depth,
                glyph_depth,
                nested_visited,
                nested_visited_type3,
                nested_arenas,
                self.mode,
                self.page_icc_alt,
            )
        };
        let resolve_shading =
            |name: &str, scope: &Rc<BTreeMap<String, Value>>, nested_arenas: &mut ParseArenas| {
                self.doc
                    .resolve_shading_entry(name, scope, nested_arenas, self.page_icc_alt)
            };
        let resolve_pattern = |name: &str,
                               scope: &Rc<BTreeMap<String, Value>>,
                               parent_ctm: Matrix,
                               tint_color: Option<content::Color>,
                               depth: usize,
                               glyph_depth: usize,
                               nested_visited: &mut BTreeSet<ObjectRef>,
                               nested_visited_type3: &mut BTreeSet<(String, String)>,
                               nested_arenas: &mut ParseArenas| {
            self.doc.resolve_pattern_entry(
                name,
                scope,
                parent_ctm,
                self.page_transform,
                tint_color,
                depth,
                glyph_depth,
                nested_visited,
                nested_visited_type3,
                nested_arenas,
                self.mode,
                self.page_icc_alt,
            )
        };
        let is_watermark_property = |name: &str, scope: &Rc<BTreeMap<String, Value>>| {
            self.doc.is_watermark_property_entry(name, scope)
        };
        let decode_inline_image =
            |dict: &BTreeMap<String, Value>,
             raw_bytes: &[u8],
             scope: &Rc<BTreeMap<String, Value>>| {
                self.doc.decode_inline_image_entry(dict, raw_bytes, scope)
            };
        let inline_image_components =
            |dict: &BTreeMap<String, Value>, scope: &Rc<BTreeMap<String, Value>>| {
                self.doc.inline_image_components(dict, scope)
            };
        let callbacks = ContentCallbacks {
            resolve_xobject: &resolve_xobject,
            resolve_color_space: &resolve_color_space,
            resolve_soft_mask: &resolve_soft_mask,
            resolve_shading: &resolve_shading,
            resolve_pattern: &resolve_pattern,
            is_watermark_property: &is_watermark_property,
            decode_inline_image: &decode_inline_image,
            inline_image_components: &inline_image_components,
        };
        parse_content_into(
            bytes,
            page_transform,
            resources,
            raw_resources,
            config,
            visited,
            visited_type3,
            arenas,
            &callbacks,
        )
        .map_err(|error| match error {
            ContentError::Resolver(error) | ContentError::Parse(error) => error,
        })
    }
}

struct AnnotationAppearances {
    commands: Vec<DisplayCommand>,
    text_runs: Vec<TextRun>,
    annot_texts: BTreeMap<usize, String>,
}

struct ParsedPage {
    commands: Vec<DisplayCommand>,
    text_runs: Vec<TextRun>,
    ap_commands: Vec<DisplayCommand>,
    ap_text_runs: Vec<TextRun>,
    ap_annot_texts: BTreeMap<usize, String>,
    arenas: ParseArenas,
    approximated_font: bool,
    icc_alternate_used: bool,
    total_text_codes: u64,
    unmapped_text_codes: u64,
    invisible_text_glyphs: u64,
    visible_non_ws_chars: u64,
    page_visual_issues: Vec<VisualIssue>,
    trace_resources: Vec<PdfTraceResource>,
}

struct ContentStreams {
    bytes: Vec<u8>,
    segments: Vec<ContentSegment>,
}

impl ContentStreams {
    fn location(&self, offset: u64) -> ErrorLocation {
        let segment = self
            .segments
            .iter()
            .find(|segment| offset >= segment.start && offset < segment.end)
            .or_else(|| self.segments.last());
        match segment {
            Some(segment) => ErrorLocation {
                object: Some(segment.object.clone()),
                offset: Some(offset.saturating_sub(segment.start)),
                ..ErrorLocation::default()
            },
            None => ErrorLocation {
                offset: Some(offset),
                ..ErrorLocation::default()
            },
        }
    }
}

struct ContentSegment {
    start: u64,
    end: u64,
    object: String,
}

fn invert_matrix_f64_values(m: Matrix) -> Option<[f64; 6]> {
    let a = f64::from(m.a);
    let b = f64::from(m.b);
    let c = f64::from(m.c);
    let d = f64::from(m.d);
    let e = f64::from(m.e);
    let f = f64::from(m.f);
    let det = a * d - b * c;
    if !det.is_finite() || det.abs() <= 1e-12 {
        return None;
    }
    let inv = 1.0 / det;
    let out = [
        d * inv,
        -b * inv,
        -c * inv,
        a * inv,
        (c * f - d * e) * inv,
        (b * e - a * f) * inv,
    ];
    out.iter().all(|v| v.is_finite()).then_some(out)
}

fn decrypt_value(
    decryptor: &Decryptor,
    reference: ObjectRef,
    value: &mut Value,
    depth: usize,
) -> Result<(), DocsightError> {
    if depth > 64 {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF encrypted object nesting".to_owned(),
            limit: 64,
        });
    }
    match value {
        Value::String(bytes) => *bytes = decryptor.decrypt_string(reference, bytes)?,
        Value::Array(values) => {
            for item in values {
                decrypt_value(decryptor, reference, item, depth + 1)?;
            }
        }
        Value::Dict(entries) => {
            for item in entries.values_mut() {
                decrypt_value(decryptor, reference, item, depth + 1)?;
            }
        }
        Value::Stream(stream) => {
            for item in stream.dict.values_mut() {
                decrypt_value(decryptor, reference, item, depth + 1)?;
            }
            if !matches!(stream.dict.get("Type"), Some(Value::Name(name)) if name == "XRef") {
                stream.decrypt_ref = Some(reference);
            }
        }
        _ => {}
    }
    Ok(())
}

fn trace_resources(
    fonts: &BTreeMap<String, Rc<FontInfo>>,
    xobjects: &BTreeSet<String>,
    graphics_states: &BTreeMap<String, ExtGraphicsState>,
) -> Vec<PdfTraceResource> {
    let mut resources = Vec::new();
    resources.extend(fonts.iter().map(|(name, font)| {
        PdfTraceResource {
            name: name.clone(),
            kind: PdfTraceResourceKind::Font,
            target: font.base_font.clone(),
            content_sha256: font
                .outline
                .as_ref()
                .map(|program| program.sha256().to_owned()),
        }
    }));
    resources.extend(graphics_states.keys().map(|name| PdfTraceResource {
        name: name.clone(),
        kind: PdfTraceResourceKind::GraphicsState,
        target: "ExtGState".to_owned(),
        content_sha256: None,
    }));
    resources.extend(xobjects.iter().map(|name| PdfTraceResource {
        name: name.clone(),
        kind: PdfTraceResourceKind::XObject,
        target: "XObject".to_owned(),
        content_sha256: None,
    }));
    resources
}

fn trace_display_operation(
    command: &DisplayCommand,
    text_runs: &[TextRun],
    clip_arena: &ClipArena,
) -> Result<Option<PdfTraceDisplayOperation>, DocsightError> {
    Ok(match command {
        DisplayCommand::Shading { .. } => None,
        DisplayCommand::Text(run_index) => {
            let run = text_runs
                .get(*run_index)
                .ok_or_else(|| DocsightError::BackendFailure {
                    backend: "docsight-pdf".to_owned(),
                    message: "text display command referenced an unknown text run".to_owned(),
                })?;
            Some(PdfTraceDisplayOperation::Text {
                text: run.text.clone(),
                bbox: run.bbox,
                font_size_pt: run.font_size,
                font_name: run.font_name.clone(),
                bold: run.bold,
                color_argb: run.argb,
                stroke_color_argb: run.stroke_argb,
                stroke_width_pt: run.stroke_style.width,
                render_mode: run.render_mode,
                mirrored_x: run.mirrored_x,
                clips: trace_clips(&run.clips, clip_arena)?,
            })
        }
        DisplayCommand::Fill {
            path,
            paint,
            even_odd,
            clips,
            ..
        } => Some(PdfTraceDisplayOperation::Fill {
            path: path.iter().map(trace_path_segment).collect(),
            color_argb: paint_argb(*paint),
            fill_rule: trace_fill_rule(*even_odd),
            clips: trace_clips(clips, clip_arena)?,
        }),
        DisplayCommand::Stroke {
            path,
            paint,
            style,
            clips,
            ..
        } => Some(PdfTraceDisplayOperation::Stroke {
            path: path.iter().map(trace_path_segment).collect(),
            color_argb: paint_argb(*paint),
            width_pt: style.width,
            line_cap: match style.cap {
                LineCap::Butt => PdfTraceLineCap::Butt,
                LineCap::Round => PdfTraceLineCap::Round,
                LineCap::Square => PdfTraceLineCap::Square,
            },
            line_join: match style.join {
                LineJoin::Miter => PdfTraceLineJoin::Miter,
                LineJoin::Round => PdfTraceLineJoin::Round,
                LineJoin::Bevel => PdfTraceLineJoin::Bevel,
            },
            miter_limit: style.miter_limit,
            dash_pattern_pt: style.dash.clone(),
            dash_phase_pt: style.dash_phase,
            clips: trace_clips(clips, clip_arena)?,
        }),
        DisplayCommand::Image {
            bbox,
            resource_name,
            clips,
            ..
        } => Some(PdfTraceDisplayOperation::Figure {
            bbox: *bbox,
            resource_name: resource_name.clone(),
            clips: trace_clips(clips, clip_arena)?,
        }),
    })
}

fn trace_path_segment(segment: &PathSegment) -> PdfTracePathSegment {
    match segment {
        PathSegment::Move(point) => PdfTracePathSegment::Move {
            point: trace_point(*point),
        },
        PathSegment::Line(point) => PdfTracePathSegment::Line {
            point: trace_point(*point),
        },
        PathSegment::Cubic(control_1, control_2, end) => PdfTracePathSegment::Cubic {
            control_1: trace_point(*control_1),
            control_2: trace_point(*control_2),
            end: trace_point(*end),
        },
        PathSegment::Close => PdfTracePathSegment::Close,
    }
}

fn trace_clips(
    clips: &[ClipId],
    clip_arena: &ClipArena,
) -> Result<Vec<PdfTraceClip>, DocsightError> {
    clips
        .iter()
        .map(|&id| {
            let clip = clip_arena
                .get(id)
                .ok_or_else(|| DocsightError::BackendFailure {
                    backend: "docsight-pdf".to_owned(),
                    message: format!("clip region {} was missing from page arena", id.0),
                })?;
            Ok(PdfTraceClip {
                polygons: clip
                    .polygons
                    .iter()
                    .map(|polygon| polygon.iter().copied().map(trace_point).collect())
                    .collect(),
                fill_rule: trace_fill_rule(clip.even_odd),
            })
        })
        .collect()
}

fn trace_point(point: Point) -> PdfTracePoint {
    PdfTracePoint {
        x: point.x,
        y: point.y,
    }
}

fn trace_fill_rule(even_odd: bool) -> PdfTraceFillRule {
    if even_odd {
        PdfTraceFillRule::EvenOdd
    } else {
        PdfTraceFillRule::Nonzero
    }
}

fn paint_argb(paint: Paint) -> u32 {
    let alpha = (paint.alpha * 255.0).round() as u32;
    alpha << 24
        | u32::from(paint.color.red) << 16
        | u32::from(paint.color.green) << 8
        | u32::from(paint.color.blue)
}

struct ObjectStreamIndex {
    data: Vec<u8>,
    entries: Vec<(u32, usize)>,
}

pub(crate) struct ObjectStore {
    pub(crate) source: Arc<dyn ByteSource>,
    xref: Xref,
    cursor: RefCell<Option<WindowCursor>>,
    object_streams: RefCell<ByteLru<u32, Rc<ObjectStreamIndex>>>,
    decryptor: Option<Decryptor>,
    encrypt_ref: Option<ObjectRef>,
    max_objects: usize,
    max_decoded_stream_bytes: Option<u64>,
}

impl ObjectStore {
    pub(crate) fn open_raw_stream_reader<'a>(
        &self,
        stream: &'a StreamValue,
    ) -> Result<Box<dyn Read + 'a>, DocsightError> {
        let base: Box<dyn Read + 'a> = Box::new(stream.data.open_reader(&self.source)?);
        let crypt_override = filters::stream_crypt_filter_name(&stream.dict)?;
        if let Some(reference) = stream.decrypt_ref
            && let Some(decryptor) = &self.decryptor
        {
            let cipher = if let Some(filter_name) = crypt_override {
                decryptor.resolve_crypt_filter(&filter_name)?
            } else if matches!(stream.dict.get("Type"), Some(Value::Name(name)) if name == "Metadata")
                && !decryptor.encrypt_metadata()
            {
                crypt::Cipher::None
            } else if matches!(stream.dict.get("Type"), Some(Value::Name(name)) if name == "EmbeddedFile")
            {
                decryptor.embedded_file_cipher()
            } else {
                decryptor.stream_cipher()
            };
            decryptor.decrypt_stream_reader_with_cipher(cipher, reference, base)
        } else if let Some(filter_name) = crypt_override {
            if filter_name == "Identity" {
                Ok(base)
            } else {
                Err(malformed(
                    "named Crypt filter requires an encrypted document",
                ))
            }
        } else {
            Ok(base)
        }
    }

    pub(crate) fn open_decoded_stream_reader<'a>(
        &self,
        stream: &'a StreamValue,
    ) -> Result<Box<dyn Read + 'a>, DocsightError> {
        let raw = self.open_raw_stream_reader(stream)?;
        filters::open_decoded_stream_reader(&stream.dict, raw, false, self.max_decoded_stream_bytes)
    }

    pub(crate) fn open_decoded_stream_reader_unbounded<'a>(
        &self,
        stream: &'a StreamValue,
    ) -> Result<Box<dyn Read + 'a>, DocsightError> {
        let raw = self.open_raw_stream_reader(stream)?;
        filters::open_decoded_stream_reader(&stream.dict, raw, false, None)
    }

    pub(crate) fn open_decoded_stream_reader_without_final_filter<'a>(
        &self,
        stream: &'a StreamValue,
    ) -> Result<Box<dyn Read + 'a>, DocsightError> {
        let raw = self.open_raw_stream_reader(stream)?;
        filters::open_decoded_stream_reader(&stream.dict, raw, true, self.max_decoded_stream_bytes)
    }

    pub(crate) fn decode_stream(&self, stream: &StreamValue) -> Result<Vec<u8>, DocsightError> {
        let mut reader = self.open_decoded_stream_reader(stream)?;
        filters::read_stream_to_vec(&mut reader)
    }

    pub(crate) fn decode_stream_without_final_filter(
        &self,
        stream: &StreamValue,
    ) -> Result<Vec<u8>, DocsightError> {
        let mut reader = self.open_decoded_stream_reader_without_final_filter(stream)?;
        filters::read_stream_to_vec(&mut reader)
    }

    fn parse_indirect_object(
        &self,
        offset: u64,
        reference: ObjectRef,
    ) -> Result<Value, DocsightError> {
        let mut cursor = self
            .cursor
            .borrow_mut()
            .take()
            .unwrap_or_else(|| WindowCursor::new(Arc::clone(&self.source)));
        let result = parse_object_from_cursor_with_limit(
            &mut cursor,
            offset,
            reference,
            &self.xref.entries,
            &self.xref.normalizations,
            self.max_objects,
        );
        *self.cursor.borrow_mut() = Some(cursor);
        result
    }

    fn object(&self, reference: ObjectRef) -> Result<Value, DocsightError> {
        let entry = self.xref.entries.get(&reference).copied().ok_or_else(|| {
            malformed(format!(
                "missing xref entry for object {}",
                reference.number
            ))
        })?;
        match entry {
            XrefEntry::Offset(offset) => {
                let mut value = self.parse_indirect_object(offset, reference)?;
                if self.encrypt_ref != Some(reference)
                    && let Some(decryptor) = &self.decryptor
                {
                    decrypt_value(decryptor, reference, &mut value, 0)?;
                }
                Ok(value)
            }
            XrefEntry::Compressed { stream, index } => {
                self.compressed_object(reference, stream, index)
            }
        }
    }

    fn compressed_object(
        &self,
        reference: ObjectRef,
        container: u32,
        index: u32,
    ) -> Result<Value, DocsightError> {
        let stream = self.object_stream(container)?;
        let index =
            usize::try_from(index).map_err(|_| malformed("object stream index is out of range"))?;
        let (number, offset) =
            stream.entries.get(index).copied().ok_or_else(|| {
                malformed(format!("object stream {container} has no entry {index}"))
            })?;
        if number != reference.number {
            return Err(malformed(format!(
                "object stream {container} entry {index} holds object {number}, not {}",
                reference.number
            )));
        }
        syntax::parse_object_stream_value_with_limit(
            &stream.data,
            offset,
            container,
            reference,
            &self.xref.normalizations,
            self.max_objects,
        )
    }

    fn object_stream(&self, container: u32) -> Result<Rc<ObjectStreamIndex>, DocsightError> {
        if let Some(cached) = self
            .object_streams
            .borrow_mut()
            .get(&container)
            .map(Rc::clone)
        {
            return Ok(cached);
        }
        let reference = ObjectRef {
            number: container,
            generation: 0,
        };
        let offset = match self.xref.entries.get(&reference).copied() {
            Some(XrefEntry::Offset(offset)) => offset,
            Some(XrefEntry::Compressed { .. }) => {
                return Err(malformed(
                    "an object stream must not live inside another object stream",
                ));
            }
            None => {
                return Err(malformed(format!(
                    "missing xref entry for object stream {container}"
                )));
            }
        };
        let mut value = self.parse_indirect_object(offset, reference)?;
        if let Some(decryptor) = &self.decryptor {
            decrypt_value(decryptor, reference, &mut value, 0)?;
        }
        let Value::Stream(stream) = value else {
            return Err(malformed(format!("object {container} is not a stream")));
        };
        if !matches!(stream.dict.get("Type"), Some(Value::Name(name)) if name == "ObjStm") {
            return Err(malformed(format!(
                "object {container} is not an object stream"
            )));
        }
        let count = match stream.dict.get("N") {
            Some(Value::Int(count)) if *count >= 0 => {
                usize::try_from(*count).map_err(|_| malformed("object stream N is out of range"))?
            }
            _ => return Err(malformed("object stream has no valid N")),
        };
        let first = match stream.dict.get("First") {
            Some(Value::Int(first)) if *first >= 0 => usize::try_from(*first)
                .map_err(|_| malformed("object stream First is out of range"))?,
            _ => return Err(malformed("object stream has no valid First")),
        };
        let data = self.decode_stream(&stream)?;
        if first > data.len() {
            return Err(malformed("object stream First is past the decoded stream"));
        }
        let entries =
            syntax::parse_object_stream_index_with_limit(&data, count, first, self.max_objects)?;
        let indexed = Rc::new(ObjectStreamIndex { data, entries });
        let entry_bytes = object_stream_bytes(&indexed);
        self.object_streams
            .borrow_mut()
            .insert(container, Rc::clone(&indexed), entry_bytes);
        Ok(indexed)
    }

    pub(crate) fn resolve(&self, value: &Value) -> Result<Value, DocsightError> {
        let mut resolved = value.clone();
        for _ in 0..64 {
            match resolved {
                Value::Ref(reference) => resolved = self.object(reference)?,
                _ => return Ok(resolved),
            }
        }
        Err(DocsightError::ResourceLimit {
            resource: "PDF indirect reference depth".to_owned(),
            limit: 64,
        })
    }

    fn resolve_dict(&self, value: &Value) -> Result<BTreeMap<String, Value>, DocsightError> {
        match self.resolve(value)? {
            Value::Dict(dict) => Ok(dict),
            _ => Err(malformed("object must resolve to a dictionary")),
        }
    }
}

#[derive(Clone, Default)]
struct InheritedPage {
    media_box: Option<NativeBox>,
    resources: Option<Value>,
    rotation: Option<u16>,
}

pub(crate) struct PageRecord {
    pub(crate) transform: PageTransform,
    media_box: NativeBox,
    crop_box: NativeBox,
    resources: Option<Value>,
    contents: Vec<Value>,
    pub(crate) annotations: Vec<Value>,
}

#[derive(Clone, Copy)]
pub(crate) struct NativeBox {
    pub(crate) x0: f32,
    pub(crate) y0: f32,
    pub(crate) x1: f32,
    pub(crate) y1: f32,
}

impl NativeBox {
    fn width(self) -> f32 {
        self.x1 - self.x0
    }

    fn height(self) -> f32 {
        self.y1 - self.y0
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_pages(
    store: &ObjectStore,
    reference: ObjectRef,
    inherited: InheritedPage,
    depth: usize,
    max_pages: u32,
    active: &mut BTreeSet<ObjectRef>,
    pages: &mut Vec<PageRecord>,
    page_ref_to_number: &mut BTreeMap<ObjectRef, u32>,
    widget_to_page: &mut BTreeMap<ObjectRef, u32>,
) -> Result<(), DocsightError> {
    if depth > 64 {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF page tree depth".to_owned(),
            limit: 64,
        });
    }
    if !active.insert(reference) {
        return Err(malformed("cycle detected in PDF page tree"));
    }
    let dict = store.resolve_dict(&Value::Ref(reference))?;
    let node_type = match dict.get("Type") {
        Some(Value::Name(value)) => value.as_str(),
        _ => return Err(malformed("page tree node has no valid Type")),
    };
    let mut current = inherited;
    if let Some(value) = dict.get("MediaBox") {
        current.media_box = Some(parse_box(store, value)?);
    }
    if let Some(value) = dict.get("Resources") {
        current.resources = Some(value.clone());
    }
    if let Some(value) = dict.get("Rotate") {
        current.rotation = Some(parse_rotation(store, value)?);
    }
    match node_type {
        "Pages" => {
            let kids = match dict.get("Kids") {
                Some(Value::Array(values)) => values,
                _ => return Err(malformed("Pages node has no Kids array")),
            };
            for kid in kids {
                let kid = match kid {
                    Value::Ref(reference) => *reference,
                    _ => return Err(malformed("page tree Kid must be an indirect reference")),
                };
                collect_pages(
                    store,
                    kid,
                    current.clone(),
                    depth + 1,
                    max_pages,
                    active,
                    pages,
                    page_ref_to_number,
                    widget_to_page,
                )?;
                if pages.len() > max_pages as usize {
                    return Err(page_limit_with(max_pages));
                }
            }
        }
        "Page" => {
            let media_box = current
                .media_box
                .ok_or_else(|| malformed("Page has no inherited MediaBox"))?;
            let effective_box = match dict.get("CropBox") {
                Some(value) => {
                    let crop = parse_box(store, value)?;
                    let intersection = NativeBox {
                        x0: media_box.x0.max(crop.x0),
                        y0: media_box.y0.max(crop.y0),
                        x1: media_box.x1.min(crop.x1),
                        y1: media_box.y1.min(crop.y1),
                    };
                    if intersection.width() <= 0.0 || intersection.height() <= 0.0 {
                        return Err(malformed(
                            "CropBox does not intersect MediaBox with positive area",
                        ));
                    }
                    intersection
                }
                None => media_box,
            };
            let rotation = current.rotation.unwrap_or(0);
            let user_unit = match dict.get("UserUnit") {
                Some(value) => parse_user_unit(store, value)?,
                None => 1.0,
            };
            let transform = PageTransform::from_box(
                effective_box.x0,
                effective_box.y0,
                effective_box.width(),
                effective_box.height(),
                rotation,
                user_unit,
            );
            if !transform.width_pt().is_finite()
                || !transform.height_pt().is_finite()
                || transform.width_pt() <= 0.0
                || transform.height_pt() <= 0.0
            {
                return Err(malformed("PDF page dimensions after UserUnit are invalid"));
            }
            let contents = match dict.get("Contents") {
                None => Vec::new(),
                Some(Value::Array(values)) => values.clone(),
                Some(value) => match store.resolve(value)? {
                    Value::Array(values) => values,
                    Value::Stream(_) => vec![value.clone()],
                    _ => return Err(malformed("Contents must be a stream or array of streams")),
                },
            };
            let annotations = match dict.get("Annots") {
                None => Vec::new(),
                Some(value) => match store.resolve(value)? {
                    Value::Array(values) => values,
                    Value::Null => Vec::new(),
                    _ => return Err(malformed("Annots must be an array")),
                },
            };
            let page_number = u32::try_from(pages.len() + 1).map_err(|_| page_limit())?;
            page_ref_to_number.insert(reference, page_number);
            for annot in &annotations {
                if let Value::Ref(annot_ref) = annot {
                    widget_to_page.insert(*annot_ref, page_number);
                }
            }
            pages.push(PageRecord {
                transform,
                media_box,
                crop_box: effective_box,
                resources: current.resources,
                contents,
                annotations,
            });
        }
        _ => return Err(malformed("invalid page tree node Type")),
    }
    active.remove(&reference);
    Ok(())
}

fn parse_rotation(store: &ObjectStore, value: &Value) -> Result<u16, DocsightError> {
    let raw = match store.resolve(value)? {
        Value::Int(raw) => raw,
        _ => return Err(malformed("PDF page Rotate must be an integer")),
    };
    if raw % 90 != 0 {
        return Err(malformed("PDF page Rotate must be a multiple of 90"));
    }
    Ok(raw.rem_euclid(360) as u16)
}

fn parse_user_unit(store: &ObjectStore, value: &Value) -> Result<f32, DocsightError> {
    let unit = pdf_number(&store.resolve(value)?)?;
    if !unit.is_finite() || unit <= 0.0 {
        return Err(malformed("PDF page UserUnit must be positive and finite"));
    }
    Ok(unit)
}

pub(crate) fn parse_box(store: &ObjectStore, value: &Value) -> Result<NativeBox, DocsightError> {
    let value = store.resolve(value)?;
    let values = match value {
        Value::Array(values) if values.len() == 4 => values,
        _ => return Err(malformed("page box must be an array of four numbers")),
    };
    let x0 = pdf_number(&values[0])?;
    let y0 = pdf_number(&values[1])?;
    let x1 = pdf_number(&values[2])?;
    let y1 = pdf_number(&values[3])?;
    if !x0.is_finite() || !y0.is_finite() || !x1.is_finite() || !y1.is_finite() {
        return Err(malformed("page box has non-finite geometry"));
    }
    let normalized = NativeBox {
        x0: x0.min(x1),
        y0: y0.min(y1),
        x1: x0.max(x1),
        y1: y0.max(y1),
    };
    if normalized.width() <= 0.0 || normalized.height() <= 0.0 {
        return Err(malformed("page box has zero width or height"));
    }
    Ok(normalized)
}

fn pdf_number(value: &Value) -> Result<f32, DocsightError> {
    match value {
        Value::Int(value) => Ok(*value as f32),
        Value::Real(value) => Ok(*value),
        _ => Err(malformed("page box coordinate must be numeric")),
    }
}

fn page_image_coverage_ratio(
    commands: &[DisplayCommand],
    page_width: f32,
    page_height: f32,
) -> f32 {
    let page_area = f64::from(page_width) * f64::from(page_height);
    if !page_area.is_finite() || page_area <= 0.0 {
        return 0.0;
    }
    let Ok(page_rect) = Rect::new(0.0, 0.0, page_width, page_height) else {
        return 0.0;
    };
    let mut covered = 0.0_f64;
    for command in commands {
        if let DisplayCommand::Image { bbox, .. } = command
            && let Some(clipped) = bbox.intersection(page_rect)
        {
            covered += f64::from(clipped.width()) * f64::from(clipped.height());
        }
    }
    (covered / page_area).clamp(0.0, 1.0) as f32
}

fn is_hybrid_scanned_page(
    image_coverage: f32,
    text_runs_empty: bool,
    invisible_text_glyphs: u64,
    visible_non_ws_chars: u64,
) -> bool {
    if text_runs_empty || image_coverage < 0.70 {
        return false;
    }
    invisible_text_glyphs > 0 || visible_non_ws_chars <= 40
}

fn invisible_text_warning(page: u32, invisible_glyphs: u64, total_glyphs: u64) -> Diagnostic {
    let ratio = if total_glyphs > 0 {
        invisible_glyphs as f32 / total_glyphs as f32
    } else {
        0.0
    };
    Diagnostic {
        code: "PDF_INVISIBLE_TEXT_LAYER".to_owned(),
        severity: DiagnosticSeverity::Warning,
        message: format!(
            "page {page} contains {invisible_glyphs} of {total_glyphs} glyphs rendered invisibly ({:.1}%)",
            ratio * 100.0
        ),
        effect: "invisible text render mode 3 is commonly produced by an OCR overlay; verify alignment against the rendered page"
            .to_owned(),
        object: None,
        page: Some(page),
        occurrences: None,
    }
}

fn hybrid_scanned_warning(
    page: u32,
    image_coverage: f32,
    invisible_glyphs: u64,
    visible_non_ws_chars: u64,
) -> Diagnostic {
    Diagnostic {
        code: "PDF_HYBRID_SCANNED_PAGE".to_owned(),
        severity: DiagnosticSeverity::Warning,
        message: format!(
            "page {page} has {:.1}% raster image coverage with {visible_non_ws_chars} visible non-whitespace characters and {invisible_glyphs} invisible glyphs",
            image_coverage * 100.0
        ),
        effect: "most of the page is rasterized content alongside sparse or invisible text; visual inspection is advised because this engine does not perform OCR"
            .to_owned(),
        object: None,
        page: Some(page),
        occurrences: None,
    }
}

fn no_text_layer_warning(page: u32) -> Diagnostic {
    Diagnostic {
        code: "PDF_PAGE_HAS_NO_TEXT_LAYER".to_owned(),
        severity: DiagnosticSeverity::Warning,
        message: format!("page {page} paints only images and carries no text operators"),
        effect: "the page is a raster scan; recovering its text would require OCR, which this engine does not perform"
            .to_owned(),
        object: None,
        page: Some(page),
        occurrences: None,
    }
}

fn unmapped_text_warning(page: u32) -> Diagnostic {
    Diagnostic {
        code: "PDF_TEXT_CODE_UNMAPPED".to_owned(),
        severity: DiagnosticSeverity::Warning,
        message: format!("page {page} shows text codes the font ToUnicode CMap does not map"),
        effect: "those codes are extracted as the Unicode replacement character".to_owned(),
        object: None,
        page: Some(page),
        occurrences: None,
    }
}

fn info_unreadable_warning(error: &DocsightError) -> Diagnostic {
    Diagnostic::warning(
        "PDF_INFO_UNREADABLE",
        format!("the document information dictionary cannot be read: {error}"),
        "title, author, subject, producer and dates are reported as unknown; text and structure are unaffected",
    )
}

fn combine_alpha(
    base: Option<&[u8]>,
    extra: Option<&[u8]>,
) -> Result<Option<Vec<u8>>, DocsightError> {
    match (base, extra) {
        (None, None) => Ok(None),
        (Some(values), None) | (None, Some(values)) => Ok(Some(values.to_vec())),
        (Some(base), Some(extra)) => {
            if base.len() != extra.len() {
                return Err(images::image_error(
                    "alpha buffers have different sample counts",
                ));
            }
            let mut combined = vec![0_u8; base.len()];
            for (slot, (&left, &right)) in combined.iter_mut().zip(base.iter().zip(extra.iter())) {
                *slot = u8::try_from(u16::from(left) * u16::from(right) / 255)
                    .map_err(|_| images::image_error("combined alpha sample is out of range"))?;
            }
            Ok(Some(combined))
        }
    }
}

fn color_key_ranges(
    values: &[u16],
    components: usize,
    max_sample: u16,
) -> Result<Vec<images::ColorKeyRange>, DocsightError> {
    if values.len() != components * 2 {
        return Err(malformed(format!(
            "Mask color-key array must hold {} values",
            components * 2
        )));
    }
    values
        .chunks_exact(2)
        .map(|pair| {
            if pair[0] > pair[1] || pair[1] > max_sample {
                return Err(malformed(
                    "Mask color-key range is outside the sample domain or reversed",
                ));
            }
            Ok(images::ColorKeyRange {
                min: pair[0],
                max: pair[1],
            })
        })
        .collect()
}

fn header_offset_warning(offset: usize) -> Diagnostic {
    Diagnostic::warning(
        "PDF_HEADER_OFFSET",
        format!("the PDF header follows {offset} leading whitespace or NUL bytes"),
        "byte offsets inside the PDF are read relative to the header, as PDF readers do",
    )
}

fn icc_alternate_warning(page: u32) -> Diagnostic {
    Diagnostic {
        code: "PDF_ICC_ALTERNATE_USED".to_owned(),
        severity: DiagnosticSeverity::Warning,
        message: format!(
            "page {page} uses an ICCBased color space whose /Alternate space was substituted for the ICC profile"
        ),
        effect: "colors are converted using the declared /Alternate color space instead of full ICC profile transformation".to_owned(),
        object: None,
        page: Some(page),
        occurrences: None,
    }
}

fn font_outline_warning(page: u32) -> Diagnostic {
    Diagnostic {
        code: "PDF_FONT_OUTLINE_MISSING".to_owned(),
        severity: DiagnosticSeverity::Warning,
        message: format!(
            "page {page} contains text whose font program does not provide glyph outlines"
        ),
        effect:
            "the text layer stays exact, but rasterizing this page fails without the font outlines"
                .to_owned(),
        object: None,
        page: Some(page),
        occurrences: None,
    }
}

fn graphics_state_visual_warnings(
    page: u32,
    parsed: &ParsedPage,
    objects: &[(ObjectId, Rect)],
) -> Result<Vec<Diagnostic>, DocsightError> {
    let mut warning_targets = BTreeSet::new();
    for issue in &parsed.page_visual_issues {
        warning_targets.insert((issue.clone(), None));
    }
    let command_groups = [
        (parsed.commands.as_slice(), parsed.text_runs.as_slice()),
        (
            parsed.ap_commands.as_slice(),
            parsed.ap_text_runs.as_slice(),
        ),
    ];
    for (commands, text_runs) in command_groups {
        for command in commands {
            let (issues, bbox) = command_visual_evidence(command, text_runs)?;
            for issue in issues {
                let affected = bbox
                    .map(|bbox| {
                        objects
                            .iter()
                            .filter(|(_, object_bbox)| bbox.intersects(*object_bbox))
                            .map(|(id, _)| *id)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if affected.is_empty() {
                    warning_targets.insert((issue.clone(), None));
                } else {
                    warning_targets.extend(
                        affected
                            .into_iter()
                            .map(|object| (issue.clone(), Some(object))),
                    );
                }
            }
        }
    }
    Ok(warning_targets
        .into_iter()
        .map(|(issue, object)| visual_warning(page, issue, object))
        .collect())
}

fn command_visual_evidence<'a>(
    command: &'a DisplayCommand,
    text_runs: &'a [TextRun],
) -> Result<(&'a [VisualIssue], Option<Rect>), DocsightError> {
    match command {
        DisplayCommand::Text(run_index) => {
            let run = text_runs
                .get(*run_index)
                .ok_or_else(|| DocsightError::BackendFailure {
                    backend: "docsight-pdf".to_owned(),
                    message: "text display command referenced an unknown text run".to_owned(),
                })?;
            Ok((&run.visual_issues, Some(run.bbox)))
        }
        DisplayCommand::Image {
            bbox,
            visual_issues,
            ..
        } => Ok((visual_issues, Some(*bbox))),
        DisplayCommand::Fill {
            path,
            visual_issues,
            ..
        }
        | DisplayCommand::Stroke {
            path,
            visual_issues,
            ..
        } => Ok((visual_issues, path_bbox(path))),
        DisplayCommand::Shading { visual_issues, .. } => Ok((visual_issues, None)),
    }
}

fn path_bbox(path: &[PathSegment]) -> Option<Rect> {
    let points = path.iter().flat_map(|segment| match segment {
        PathSegment::Move(point) | PathSegment::Line(point) => vec![*point],
        PathSegment::Cubic(control_1, control_2, end) => vec![*control_1, *control_2, *end],
        PathSegment::Close => Vec::new(),
    });
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for point in points {
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
    }
    if !min_x.is_finite() {
        return None;
    }
    if min_x == max_x {
        max_x += 0.001;
    }
    if min_y == max_y {
        max_y += 0.001;
    }
    Rect::new(min_x, min_y, max_x, max_y).ok()
}

fn visual_warning(page: u32, issue: VisualIssue, object: Option<ObjectId>) -> Diagnostic {
    let (code, message, effect) = match issue {
        VisualIssue::ExtGraphicsState(key) => (
            "PDF_EXTGSTATE_IGNORED",
            format!("page {page} paints content with unsupported ExtGState entry {key}"),
            "the affected object's pixels omit this graphics-state behavior",
        ),
        VisualIssue::SoftMask => (
            "PDF_SOFT_MASK_IGNORED",
            format!("page {page} paints content under a PDF soft mask"),
            "the affected object's pixels are painted without their transparency mask",
        ),
        VisualIssue::BlendMode(name) => (
            "PDF_BLEND_MODE_UNSUPPORTED",
            format!("page {page} paints content with unsupported blend mode {name}"),
            "the affected object's pixels are composited without the declared blend mode",
        ),
        VisualIssue::ColorSpace(name) => (
            "PDF_COLOR_SPACE_UNSUPPORTED",
            format!("page {page} paints content in unsupported color space {name}"),
            "the affected object's pixels use black instead of a calibrated color conversion",
        ),
        VisualIssue::Pattern(name) => (
            "PDF_PATTERN_PAINT_UNSUPPORTED",
            format!("page {page} paints content with unsupported pattern {name}"),
            "the affected object's pixels use the previous flat color instead of the pattern",
        ),
        VisualIssue::Shading(name) => (
            "PDF_SHADING_UNSUPPORTED",
            format!("page {page} paints an unsupported shading resource {name}"),
            "the shaded area is left unpainted; text and structure on the page are unaffected",
        ),
        VisualIssue::TextClip => (
            "PDF_CLIP_TEXT_VISUAL",
            format!("page {page} uses a clipping text rendering mode"),
            "the affected text was extracted, but its outline was not added to the clipping path",
        ),
        VisualIssue::NonUniformStroke => (
            "PDF_NON_UNIFORM_STROKE_VISUAL",
            format!("page {page} strokes a path under a non-uniform transform"),
            "stroke width is approximated by the area-preserving mean of both axis scales",
        ),
        VisualIssue::NegativeFontSize => (
            "PDF_NEGATIVE_FONT_SIZE_VISUAL",
            format!("page {page} uses a negative PDF font size"),
            "the affected text was extracted, but the complete signed font transform is not reproduced by the axis-aligned renderer",
        ),
    };
    Diagnostic {
        code: code.to_owned(),
        severity: DiagnosticSeverity::Warning,
        message,
        effect: effect.to_owned(),
        object,
        page: Some(page),
        occurrences: None,
    }
}

fn page_limit() -> DocsightError {
    page_limit_with(MAX_PAGES)
}

fn page_limit_with(limit: u32) -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "PDF pages".to_owned(),
        limit: u64::from(limit),
    }
}

fn parsed_page_bytes(page: &ParsedPage) -> usize {
    let mut total = std::mem::size_of::<ParsedPage>()
        .saturating_add(page.arenas.approx_bytes())
        .saturating_add(
            page.commands
                .len()
                .saturating_add(page.ap_commands.len())
                .saturating_mul(std::mem::size_of::<DisplayCommand>()),
        )
        .saturating_add(
            page.text_runs
                .len()
                .saturating_add(page.ap_text_runs.len())
                .saturating_mul(std::mem::size_of::<TextRun>()),
        )
        .saturating_add(
            page.page_visual_issues
                .len()
                .saturating_mul(std::mem::size_of::<VisualIssue>()),
        )
        .saturating_add(
            page.trace_resources
                .len()
                .saturating_mul(std::mem::size_of::<PdfTraceResource>()),
        )
        .saturating_add(64);
    for run in page.text_runs.iter().chain(page.ap_text_runs.iter()) {
        total = total
            .saturating_add(run.text.len())
            .saturating_add(run.font_name.len())
            .saturating_add(
                run.glyphs
                    .len()
                    .saturating_mul(std::mem::size_of::<font::GlyphRef>()),
            );
    }
    for text in page.ap_annot_texts.values() {
        total = total.saturating_add(text.len());
    }
    for command in page.commands.iter().chain(page.ap_commands.iter()) {
        if let DisplayCommand::Image {
            image: Some(image), ..
        } = command
        {
            total = total.saturating_add(image.rgba.len());
        }
    }
    total
}

fn xobject_entry_bytes(entry: &XObjectEntry) -> usize {
    let base = std::mem::size_of::<XObjectEntry>()
        .saturating_add(std::mem::size_of::<ObjectRef>())
        .saturating_add(64);
    match entry {
        XObjectEntry::Image(image) => base
            .saturating_add(std::mem::size_of::<docsight_core::DecodedImage>())
            .saturating_add(image.rgba.len()),
        XObjectEntry::ImageMask { alpha, .. } => base
            .saturating_add(std::mem::size_of::<Vec<u8>>())
            .saturating_add(alpha.len()),
        XObjectEntry::ImageMetadata { .. } | XObjectEntry::Recursive => base,
        XObjectEntry::Form(form) => base
            .saturating_add(std::mem::size_of::<FormXObject>())
            .saturating_add(form.content.len())
            .saturating_add(form.resources.fonts.len().saturating_mul(64)),
    }
}

fn object_stream_bytes(index: &ObjectStreamIndex) -> usize {
    std::mem::size_of::<ObjectStreamIndex>()
        .saturating_add(index.data.len())
        .saturating_add(
            index
                .entries
                .len()
                .saturating_mul(std::mem::size_of::<(u32, usize)>()),
        )
        .saturating_add(64)
}

fn content_limit(limit: u64) -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "decoded PDF content bytes".to_owned(),
        limit,
    }
}

pub fn parse_pdf(source: &DocumentSource) -> Result<Document, DocsightError> {
    let pdf = PdfDocument::open(source)?;
    pdf.to_document()
}

#[doc(hidden)]
pub mod stream_probe {
    use super::{content, filters, images, syntax::Value};
    use docsight_core::DocsightError;
    use std::collections::BTreeMap;
    use std::io::Cursor;

    pub fn decode_filtered_stream(
        filter_names: &[&str],
        predictor: Option<(i64, i64, i64, i64)>,
        early_change: Option<i64>,
        data: &[u8],
        max_output_bytes: Option<u64>,
    ) -> Result<Vec<u8>, DocsightError> {
        let mut dict = BTreeMap::new();
        if filter_names.len() == 1 {
            dict.insert("Filter".to_owned(), Value::Name(filter_names[0].to_owned()));
        } else if !filter_names.is_empty() {
            dict.insert(
                "Filter".to_owned(),
                Value::Array(
                    filter_names
                        .iter()
                        .map(|name| Value::Name((*name).to_owned()))
                        .collect(),
                ),
            );
        }
        let mut parms = BTreeMap::new();
        if let Some((pred, colors, bpc, columns)) = predictor {
            parms.insert("Predictor".to_owned(), Value::Int(pred));
            parms.insert("Colors".to_owned(), Value::Int(colors));
            parms.insert("BitsPerComponent".to_owned(), Value::Int(bpc));
            parms.insert("Columns".to_owned(), Value::Int(columns));
        }
        if let Some(early) = early_change {
            parms.insert("EarlyChange".to_owned(), Value::Int(early));
        }
        if !parms.is_empty() {
            dict.insert("DecodeParms".to_owned(), Value::Dict(parms));
        }
        let raw_reader = Box::new(Cursor::new(data));
        let mut reader =
            filters::open_decoded_stream_reader(&dict, raw_reader, false, max_output_bytes)?;
        filters::read_stream_to_vec(&mut reader)
    }

    pub fn parse_and_decode_to_unicode(
        cmap_bytes: &[u8],
        sample: &[u8],
    ) -> Result<String, DocsightError> {
        let map = content::parse_to_unicode(cmap_bytes)?;
        map.decode(sample).map(|decoded| decoded.text)
    }

    pub fn parse_cid_cmap_bytes(cmap_bytes: &[u8]) -> Result<(), DocsightError> {
        let _ = content::parse_cid_cmap(cmap_bytes)?;
        Ok(())
    }

    pub fn decode_jpx_bytes(
        data: &[u8],
        max_raster_pixels: u64,
    ) -> Result<(u32, u32, usize), DocsightError> {
        let image = images::decode_jpx(data, max_raster_pixels)?;
        Ok((image.width, image.height, image.data.len()))
    }

    pub fn decode_jbig2_bytes(
        data: &[u8],
        globals: Option<&[u8]>,
        declared_width: u32,
        declared_height: u32,
        max_raster_pixels: u64,
    ) -> Result<usize, DocsightError> {
        let ranges = images::default_decode_ranges(1);
        let rgba = images::decode_jbig2_to_rgba(
            data,
            globals,
            declared_width,
            declared_height,
            images::MonoRgbaParams {
                ranges: &ranges,
                alpha: None,
                color_key: None,
            },
            max_raster_pixels,
        )?;
        Ok(rgba.len())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn decode_ccitt_bytes(
        data: &[u8],
        columns: u32,
        rows: u32,
        k: i32,
        end_of_line: bool,
        rows_are_byte_aligned: bool,
        end_of_block: bool,
        invert_black: bool,
        max_raster_pixels: u64,
    ) -> Result<usize, DocsightError> {
        let encoding = match k {
            value if value < 0 => hayro_ccitt::EncodingMode::Group4,
            0 => hayro_ccitt::EncodingMode::Group3_1D,
            value => hayro_ccitt::EncodingMode::Group3_2D { k: value as u32 },
        };
        let settings = hayro_ccitt::DecodeSettings {
            columns,
            rows,
            end_of_block,
            end_of_line,
            rows_are_byte_aligned,
            encoding,
            invert_black,
        };
        let ranges = images::default_decode_ranges(1);
        let rgba = images::decode_ccitt_to_rgba(
            data,
            settings,
            columns,
            rows,
            images::MonoRgbaParams {
                ranges: &ranges,
                alpha: None,
                color_key: None,
            },
            max_raster_pixels,
        )?;
        Ok(rgba.len())
    }
}

const PDF_DOC_ENCODING_HIGH: [char; 33] = [
    '\u{2022}',
    '\u{2020}',
    '\u{2021}',
    '\u{2026}',
    '\u{2014}',
    '\u{2013}',
    '\u{0192}',
    '\u{2044}',
    '\u{2039}',
    '\u{203A}',
    '\u{2212}',
    '\u{2030}',
    '\u{201E}',
    '\u{201C}',
    '\u{201D}',
    '\u{2018}',
    '\u{2019}',
    '\u{201A}',
    '\u{2122}',
    '\u{FB01}',
    '\u{FB02}',
    '\u{0141}',
    '\u{0152}',
    '\u{0160}',
    '\u{0178}',
    '\u{017D}',
    '\u{0131}',
    '\u{0142}',
    '\u{0153}',
    '\u{0161}',
    '\u{017E}',
    char::REPLACEMENT_CHARACTER,
    '\u{20AC}',
];

const PDF_DOC_ENCODING_ACCENTS: [char; 8] = [
    '\u{02D8}', '\u{02C7}', '\u{02C6}', '\u{02D9}', '\u{02DD}', '\u{02DB}', '\u{02DA}', '\u{02DC}',
];

pub(crate) fn decode_pdf_string_exact(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        decode_utf16_be(&bytes[2..])
    } else {
        decode_pdf_doc_encoding(bytes)
    }
}

pub(crate) fn decode_pdf_text_string(bytes: &[u8]) -> Option<String> {
    let text = decode_pdf_string_exact(bytes);
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn decode_utf16_be(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect();
    char::decode_utf16(units)
        .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

fn decode_pdf_doc_encoding(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| match byte {
            0x18..=0x1F => PDF_DOC_ENCODING_ACCENTS[usize::from(byte - 0x18)],
            0x20..=0x7E => char::from(*byte),
            0x80..=0xA0 => PDF_DOC_ENCODING_HIGH[usize::from(byte - 0x80)],
            0xA1..=0xFF => char::from(*byte),
            _ => char::REPLACEMENT_CHARACTER,
        })
        .collect()
}

struct LinkTarget {
    target: String,
    is_external: bool,
}

pub(crate) fn destination_name(value: &Value) -> Option<String> {
    match value {
        Value::Name(name) => Some(name.clone()),
        Value::String(bytes) => decode_pdf_text_string(bytes),
        Value::Array(values) => match values.first() {
            Some(Value::Ref(reference)) => Some(format!("page object {}", reference.number)),
            Some(Value::Int(index)) => Some(format!("page index {index}")),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod page_cache_tests {
    use super::{PageParseMode, PdfDocument};
    use docsight_core::{DocsightError, DocumentSource, Rect};

    fn build_pdf(objects: &[(String, Option<Vec<u8>>)]) -> Vec<u8> {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (index, (header, stream_data)) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            match stream_data {
                Some(data) => {
                    pdf.extend_from_slice(
                        format!("{} 0 obj\n{header}\nstream\n", index + 1).as_bytes(),
                    );
                    pdf.extend_from_slice(data);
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

    fn single_page_image_pdf() -> Vec<u8> {
        let raw_rgb = vec![200, 30, 40, 20, 180, 40, 20, 40, 200, 250, 250, 10];
        let content = b"q 60 0 0 40 20 30 cm /Im0 Do Q".to_vec();
        build_pdf(&[
            ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
            ("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(), None),
            (
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
                None,
            ),
            (
                format!(
                    "<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>",
                    raw_rgb.len()
                ),
                Some(raw_rgb),
            ),
            (format!("<< /Length {} >>", content.len()), Some(content)),
        ])
    }

    fn three_page_blank_pdf() -> Vec<u8> {
        let content = b"q 10 10 20 20 re f Q".to_vec();
        build_pdf(&[
            ("<< /Type /Catalog /Pages 2 0 R >>".to_owned(), None),
            (
                "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".to_owned(),
                None,
            ),
            (
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << >> /Contents 6 0 R >>".to_owned(),
                None,
            ),
            (
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << >> /Contents 6 0 R >>".to_owned(),
                None,
            ),
            (
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << >> /Contents 6 0 R >>".to_owned(),
                None,
            ),
            (format!("<< /Length {} >>", content.len()), Some(content)),
        ])
    }

    #[test]
    fn to_document_skips_image_pixel_decoding_and_preserves_figure_geometry()
    -> Result<(), DocsightError> {
        let source = DocumentSource::from_bytes(single_page_image_pdf())?;
        let pdf = PdfDocument::open(&source)?;

        let doc = pdf.to_document()?;
        let stats_after_doc = pdf.stats();
        assert_eq!(stats_after_doc.image_decodes, 0);
        assert_eq!(stats_after_doc.page_parses, 1);

        let figures = doc.figures().collect::<Vec<_>>();
        assert_eq!(figures.len(), 1);
        assert_eq!(figures[0].0.bbox, Some(Rect::new(20.0, 30.0, 80.0, 70.0)?));
        assert!(
            doc.warnings
                .iter()
                .any(|warning| warning.code == "PDF_PAGE_HAS_NO_TEXT_LAYER")
        );

        let pixels_only = pdf.rasterize_with_output(1, 72, None, false)?;
        assert!(pixels_only.png.is_empty());
        assert_eq!(pixels_only.width_px, 100);
        assert_eq!(pixels_only.height_px, 100);
        let stats_after_raster = pdf.stats();
        assert_eq!(stats_after_raster.image_decodes, 1);
        assert_eq!(stats_after_raster.page_parses, 2);

        let _ = pdf.trace_page(1)?;
        let _ = pdf.page(1)?;
        let stats_after_reuse = pdf.stats();
        assert_eq!(stats_after_reuse.image_decodes, 1);
        assert_eq!(stats_after_reuse.page_parses, 2);
        assert_eq!(stats_after_reuse.page_cache_hits, 2);

        let full_png = pdf.rasterize(1, 72, None)?;
        assert_eq!(full_png.pixels, pixels_only.pixels);
        assert!(full_png.png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(pdf.stats().page_parses, 2);
        assert_eq!(pdf.stats().page_cache_hits, 3);
        Ok(())
    }

    #[test]
    fn parsed_page_cache_respects_parse_modes_and_lru_order() -> Result<(), DocsightError> {
        let source = DocumentSource::from_bytes(three_page_blank_pdf())?;
        let pdf = PdfDocument::open(&source)?.with_page_cache_limit(2);

        let metadata = pdf.parse_page(1, PageParseMode::MetadataOnly)?;
        assert!(metadata.commands.is_empty());
        assert_eq!(pdf.stats().cached_pages, 1);
        assert_eq!(pdf.stats().page_parses, 1);

        let geometry = pdf.parse_page(1, PageParseMode::GeometryAndText)?;
        assert!(!geometry.commands.is_empty());
        assert_eq!(pdf.stats().page_parses, 2);

        let _ = pdf.parse_page(1, PageParseMode::MetadataOnly)?;
        assert_eq!(pdf.stats().page_parses, 2);
        assert_eq!(pdf.stats().page_cache_hits, 1);

        let _ = pdf.parse_page(2, PageParseMode::GeometryAndText)?;
        assert_eq!(pdf.stats().cached_pages, 2);
        assert_eq!(pdf.stats().page_parses, 3);

        let _ = pdf.parse_page(1, PageParseMode::GeometryAndText)?;
        assert_eq!(pdf.stats().page_cache_hits, 2);

        let _ = pdf.parse_page(3, PageParseMode::GeometryAndText)?;
        assert_eq!(pdf.stats().cached_pages, 2);
        assert_eq!(pdf.stats().page_parses, 4);

        let _ = pdf.parse_page(1, PageParseMode::GeometryAndText)?;
        assert_eq!(pdf.stats().page_cache_hits, 3);

        let _ = pdf.parse_page(2, PageParseMode::GeometryAndText)?;
        assert_eq!(pdf.stats().page_parses, 5);
        Ok(())
    }
}

#[cfg(test)]
mod image_tests {
    use super::combine_alpha;
    use docsight_core::DocsightError;

    #[test]
    fn alpha_combination_preserves_every_sample() -> Result<(), DocsightError> {
        let base = [0, 255, 128];
        let extra = [255, 128, 128];
        assert_eq!(combine_alpha(None, None)?, None);
        assert_eq!(combine_alpha(Some(&base), None)?, Some(base.to_vec()));
        assert_eq!(combine_alpha(None, Some(&extra))?, Some(extra.to_vec()));
        assert_eq!(
            combine_alpha(Some(&base), Some(&extra))?,
            Some(vec![0, 128, 64])
        );
        Ok(())
    }

    #[test]
    fn alpha_combination_rejects_different_sample_counts() {
        assert!(matches!(
            combine_alpha(Some(&[255]), Some(&[])),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            combine_alpha(Some(&[255]), Some(&[0, 255])),
            Err(DocsightError::MalformedDocument { .. })
        ));
    }

    #[test]
    fn decoded_stream_over_64_mib_succeeds_by_default_and_respects_opt_in_budget()
    -> Result<(), DocsightError> {
        use super::{ObjectStore, StreamValue, Value, Xref};
        use crate::syntax::{Normalizations, StreamData};
        use docsight_core::{ByteLru, ByteSource, MemByteSource};
        use flate2::Compression;
        use flate2::write::ZlibEncoder;
        use std::cell::RefCell;
        use std::collections::BTreeMap;
        use std::io::{Read, Write};
        use std::sync::Arc;

        let target_len = 65_u64 * 1024 * 1024;
        let zeros = [0_u8; 64 * 1024];
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        let mut remaining = target_len;
        while remaining > 0 {
            let chunk = usize::try_from(remaining.min(zeros.len() as u64)).unwrap_or(zeros.len());
            encoder
                .write_all(&zeros[..chunk])
                .map_err(|error| super::malformed(error.to_string()))?;
            remaining -= chunk as u64;
        }
        let compressed = encoder
            .finish()
            .map_err(|error| super::malformed(error.to_string()))?;
        let compressed_len = compressed.len() as u64;
        let source: Arc<dyn ByteSource> = Arc::new(MemByteSource::from(compressed));
        let mut dict = BTreeMap::new();
        dict.insert("Filter".to_owned(), Value::Name("FlateDecode".to_owned()));
        let stream = StreamValue {
            dict,
            data: StreamData::Source {
                offset: 0,
                len: compressed_len,
            },
            decrypt_ref: None,
        };

        let unbounded_store = ObjectStore {
            source: Arc::clone(&source),
            xref: Xref {
                entries: BTreeMap::new(),
                trailer: BTreeMap::new(),
                normalizations: Normalizations::default(),
            },
            cursor: RefCell::new(None),
            object_streams: RefCell::new(ByteLru::new(usize::MAX)),
            decryptor: None,
            encrypt_ref: None,
            max_objects: usize::MAX,
            max_decoded_stream_bytes: None,
        };
        let mut reader = unbounded_store.open_decoded_stream_reader(&stream)?;
        let mut scratch = [0_u8; 64 * 1024];
        let mut total = 0_u64;
        loop {
            let read = reader
                .read(&mut scratch)
                .map_err(|error| super::malformed(error.to_string()))?;
            if read == 0 {
                break;
            }
            total = total.saturating_add(read as u64);
        }
        assert_eq!(total, target_len);

        let bounded_store = ObjectStore {
            source,
            xref: Xref {
                entries: BTreeMap::new(),
                trailer: BTreeMap::new(),
                normalizations: Normalizations::default(),
            },
            cursor: RefCell::new(None),
            object_streams: RefCell::new(ByteLru::new(usize::MAX)),
            decryptor: None,
            encrypt_ref: None,
            max_objects: usize::MAX,
            max_decoded_stream_bytes: Some(docsight_core::MAX_INSPECT_BYTES),
        };
        let mut bounded_reader = bounded_store.open_decoded_stream_reader(&stream)?;
        let mut bounded_err = None;
        loop {
            match bounded_reader.read(&mut scratch) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) => {
                    bounded_err = Some(crate::filters::unwrap_stream_io_error(
                        error,
                        "bounded stream",
                    ));
                    break;
                }
            }
        }
        assert!(matches!(
            bounded_err,
            Some(DocsightError::ResourceLimit { limit, .. })
                if limit == docsight_core::MAX_INSPECT_BYTES
        ));
        Ok(())
    }

    #[test]
    fn trim_caches_to_fraction_reclaims_cached_pdf_bytes() -> Result<(), DocsightError> {
        use docsight_core::DocumentSource;
        let stream_body = b"BT /F1 12 Tf 10 100 Td (Hi) Tj ET";
        let objects = [
            "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_owned(),
            "2 0 obj\n<< /Type /Pages /Count 1 /Kids [3 0 R] >>\nendobj\n".to_owned(),
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n".to_owned(),
            format!(
                "4 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n",
                stream_body.len(),
                std::str::from_utf8(stream_body).map_err(|_| super::malformed("utf8"))?
            ),
            "5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_owned(),
        ];
        let mut pdf_bytes = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::with_capacity(objects.len());
        for obj in &objects {
            offsets.push(pdf_bytes.len());
            pdf_bytes.extend_from_slice(obj.as_bytes());
        }
        let xref_offset = pdf_bytes.len();
        pdf_bytes.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for offset in offsets {
            pdf_bytes.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf_bytes.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        let source = DocumentSource::from_bytes(pdf_bytes)?;
        let pdf = super::PdfDocument::open(&source)?;
        let _ = pdf.parse_page(1, super::PageParseMode::GeometryAndText)?;
        let before = pdf.cached_bytes();
        assert!(before > 0);
        let freed = pdf.trim_caches_to_fraction(0.0);
        assert!(freed > 0);
        assert_eq!(pdf.cached_bytes(), 0);
        Ok(())
    }
}
