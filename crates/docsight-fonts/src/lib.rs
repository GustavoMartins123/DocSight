mod raster;

use docsight_core::{
    ByteLru, ByteSource, DocsightError, EvictionParticipant, FileByteSource, MemoryCoordinator,
    ResourceBudget, SlruCache, SlruHandle,
};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

include!(concat!(env!("OUT_DIR"), "/bundled_digests.rs"));

pub const DEFAULT_FAMILY: &str = "Liberation Sans";
pub const NORMALIZED_SANS: &str = "DejaVu Sans";
pub const NORMALIZED_PROFILE: &str = "docx-normalized-v1";
pub const FONT_DIR_ENV: &str = "DOCSIGHT_FONT_DIR";
pub const MAX_FONT_BYTES: u64 = docsight_core::DEFAULT_MAX_FONT_BYTES;
pub const MAX_FONT_FILES: usize = 128;
pub const MAX_SHAPING_CHARACTERS: usize = 1_048_576;
pub const MAX_GLYPH_RASTER_PIXELS: usize = 16_777_216;
pub const DEFAULT_SHAPING_CACHE_BYTES: usize = docsight_core::DEFAULT_SHAPING_CACHE_BYTES;
pub const DEFAULT_GLYPH_BITMAP_CACHE_BYTES: usize = docsight_core::DEFAULT_GLYPH_CACHE_BYTES;

static BUNDLED_BOOK: OnceLock<Arc<FontBook>> = OnceLock::new();
static NORMALIZED_BOOK: OnceLock<Arc<FontBook>> = OnceLock::new();
static FONT_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FontCacheBudget {
    max_font_bytes: Option<u64>,
    max_font_files: Option<usize>,
    font_cache_bytes: Option<usize>,
    shaping_cache_bytes: Option<usize>,
    glyph_cache_bytes: Option<usize>,
    max_raster_pixels: Option<u64>,
    max_memory_bytes: Option<u64>,
}

impl FontCacheBudget {
    fn from_budget(budget: &ResourceBudget) -> Self {
        Self {
            max_font_bytes: budget.max_font_bytes,
            max_font_files: budget.max_font_files,
            font_cache_bytes: budget.font_cache_bytes,
            shaping_cache_bytes: budget.shaping_cache_bytes,
            glyph_cache_bytes: budget.glyph_cache_bytes,
            max_raster_pixels: budget.max_raster_pixels,
            max_memory_bytes: budget.max_memory_bytes,
        }
    }

    fn bundled_default() -> Self {
        Self {
            max_font_bytes: None,
            max_font_files: None,
            font_cache_bytes: None,
            shaping_cache_bytes: None,
            glyph_cache_bytes: None,
            max_raster_pixels: None,
            max_memory_bytes: None,
        }
    }

    fn has_bundled_overrides(&self) -> bool {
        self.shaping_cache_bytes.is_some()
            || self.glyph_cache_bytes.is_some()
            || self.max_raster_pixels.is_some()
            || self.max_memory_bytes.is_some()
    }

    fn effective() -> Result<Self, DocsightError> {
        match ResourceBudget::from_env()? {
            Some(budget) => Ok(Self::from_budget(&budget)),
            None => Ok(Self::bundled_default()),
        }
    }
}

thread_local! {
    static SHAPE_BUFFER: RefCell<Option<rustybuzz::UnicodeBuffer>> = const { RefCell::new(None) };
}

#[derive(Clone)]
enum FontBytes {
    Static(&'static [u8]),
    Owned(Arc<[u8]>),
}

impl FontBytes {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Static(slice) => slice,
            Self::Owned(arc) => arc.as_ref(),
        }
    }
}

impl Deref for FontBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for FontBytes {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

struct LoadedFontData {
    bytes: FontBytes,
    covered_ranges: OnceLock<Vec<(u32, u32)>>,
}

impl LoadedFontData {
    fn new(bytes: FontBytes) -> Self {
        Self {
            bytes,
            covered_ranges: OnceLock::new(),
        }
    }

    fn covered_ranges(&self) -> Result<&[(u32, u32)], DocsightError> {
        if let Some(ranges) = self.covered_ranges.get() {
            return Ok(ranges);
        }
        let face = rustybuzz::Face::from_slice(self.bytes.as_slice(), 0)
            .ok_or_else(|| font_error("validated font could not be reopened"))?;
        let ranges = build_covered_ranges(&face);
        let _ = self.covered_ranges.set(ranges);
        self.covered_ranges
            .get()
            .map(Vec::as_slice)
            .ok_or_else(|| font_error("font coverage cache could not be initialized"))
    }
}

enum FontStorage {
    Static(LoadedFontData),
    Owned(LoadedFontData),
    Lazy {
        source: Arc<dyn ByteSource>,
        size_bytes: u64,
        cache_key: String,
        cache: SlruCache<String, LoadedFontData>,
    },
}

enum FaceDataGuard<'a> {
    Borrowed(&'a LoadedFontData),
    Pinned(SlruHandle<String, LoadedFontData>),
}

impl Deref for FaceDataGuard<'_> {
    type Target = LoadedFontData;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(data) => data,
            Self::Pinned(handle) => handle.deref(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Glyph {
    pub id: u16,
    pub cluster: u32,
    pub x: f32,
    pub y: f32,
    pub advance: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShapedText {
    pub glyphs: Vec<Glyph>,
    pub width: f32,
    pub ascent: f32,
    pub descent: f32,
    pub line_gap: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CachedShapedText {
    pub glyphs: Arc<[Glyph]>,
    pub width: f32,
    pub ascent: f32,
    pub descent: f32,
    pub line_gap: f32,
}

impl From<&CachedShapedText> for ShapedText {
    fn from(value: &CachedShapedText) -> Self {
        Self {
            glyphs: value.glyphs.to_vec(),
            width: value.width,
            ascent: value.ascent,
            descent: value.descent,
            line_gap: value.line_gap,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct ShapingKey {
    size_bits: u32,
    symbol_encoding: bool,
    rtl: Option<bool>,
    text: Box<str>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct BitmapKey {
    glyph_id: u16,
    size_bits: u32,
}

struct FontFaceInner {
    storage: FontStorage,
    units_per_em: f32,
    ascent: f32,
    descent: f32,
    line_gap: f32,
    underline_metrics: Option<(f32, f32)>,
    max_raster_pixels: Option<u64>,
    max_memory_bytes: Option<u64>,
    shaping_cache: Mutex<ByteLru<ShapingKey, CachedShapedText>>,
    bitmap_cache: Mutex<ByteLru<BitmapKey, Arc<CachedGlyphBitmap>>>,
}

#[derive(Clone)]
pub struct FontFace {
    inner: Arc<FontFaceInner>,
    pub family: String,
    pub bold: bool,
    pub italic: bool,
    pub sha256: String,
    unicode_symbol_encoding: bool,
}

impl std::fmt::Debug for FontFace {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FontFace")
            .field("family", &self.family)
            .field("sha256", &self.sha256)
            .finish()
    }
}

impl PartialEq for FontFace {
    fn eq(&self, other: &Self) -> bool {
        self.sha256 == other.sha256
    }
}

struct BundledFaceDescriptor {
    family: &'static str,
    family_lower: &'static str,
    bold: bool,
    italic: bool,
}

const BUNDLED_DESCRIPTORS: [BundledFaceDescriptor; 16] = [
    BundledFaceDescriptor {
        family: "DejaVu Sans",
        family_lower: "dejavu sans",
        bold: false,
        italic: false,
    },
    BundledFaceDescriptor {
        family: "DejaVu Sans",
        family_lower: "dejavu sans",
        bold: true,
        italic: false,
    },
    BundledFaceDescriptor {
        family: "DejaVu Sans",
        family_lower: "dejavu sans",
        bold: false,
        italic: true,
    },
    BundledFaceDescriptor {
        family: "DejaVu Sans",
        family_lower: "dejavu sans",
        bold: true,
        italic: true,
    },
    BundledFaceDescriptor {
        family: "Liberation Sans",
        family_lower: "liberation sans",
        bold: false,
        italic: false,
    },
    BundledFaceDescriptor {
        family: "Liberation Sans",
        family_lower: "liberation sans",
        bold: true,
        italic: false,
    },
    BundledFaceDescriptor {
        family: "Liberation Sans",
        family_lower: "liberation sans",
        bold: false,
        italic: true,
    },
    BundledFaceDescriptor {
        family: "Liberation Sans",
        family_lower: "liberation sans",
        bold: true,
        italic: true,
    },
    BundledFaceDescriptor {
        family: "Liberation Serif",
        family_lower: "liberation serif",
        bold: false,
        italic: false,
    },
    BundledFaceDescriptor {
        family: "Liberation Serif",
        family_lower: "liberation serif",
        bold: true,
        italic: false,
    },
    BundledFaceDescriptor {
        family: "Liberation Serif",
        family_lower: "liberation serif",
        bold: false,
        italic: true,
    },
    BundledFaceDescriptor {
        family: "Liberation Serif",
        family_lower: "liberation serif",
        bold: true,
        italic: true,
    },
    BundledFaceDescriptor {
        family: "Liberation Mono",
        family_lower: "liberation mono",
        bold: false,
        italic: false,
    },
    BundledFaceDescriptor {
        family: "Liberation Mono",
        family_lower: "liberation mono",
        bold: true,
        italic: false,
    },
    BundledFaceDescriptor {
        family: "Liberation Mono",
        family_lower: "liberation mono",
        bold: false,
        italic: true,
    },
    BundledFaceDescriptor {
        family: "Liberation Mono",
        family_lower: "liberation mono",
        bold: true,
        italic: true,
    },
];

fn bundled_descriptor_index(family_lower: &str, bold: bool, italic: bool) -> Option<usize> {
    BUNDLED_DESCRIPTORS.iter().position(|descriptor| {
        descriptor.family_lower == family_lower
            && descriptor.bold == bold
            && descriptor.italic == italic
    })
}

#[derive(Clone)]
struct FontBookInner {
    bundled_slots: Box<[OnceLock<FontFace>]>,
    bundled_budget: FontCacheBudget,
    has_bundled: bool,
    external_faces: BTreeMap<(String, bool, bool), FontFace>,
    normalized: bool,
    external_files: BTreeMap<String, String>,
    external_keys: BTreeSet<(String, bool, bool)>,
    external_cache: SlruCache<String, LoadedFontData>,
    fingerprint: OnceLock<String>,
}

impl std::fmt::Debug for FontBookInner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FontBookInner")
            .field("has_bundled", &self.has_bundled)
            .field(
                "materialized_bundled",
                &self
                    .bundled_slots
                    .iter()
                    .filter(|slot| slot.get().is_some())
                    .count(),
            )
            .field("external_faces", &self.external_faces)
            .field("normalized", &self.normalized)
            .field("external_files", &self.external_files)
            .field("external_keys", &self.external_keys)
            .field(
                "loaded_external_bytes",
                &self.external_cache.resident_bytes(),
            )
            .finish()
    }
}

impl PartialEq for FontBookInner {
    fn eq(&self, other: &Self) -> bool {
        self.has_bundled == other.has_bundled
            && self.external_faces == other.external_faces
            && self.normalized == other.normalized
            && self.external_files == other.external_files
            && self.external_keys == other.external_keys
    }
}

impl FontBookInner {
    fn resolve_bundled(&self, index: usize) -> Result<FontFace, DocsightError> {
        let slot = self
            .bundled_slots
            .get(index)
            .ok_or_else(|| font_error("bundled font slot index out of range"))?;
        if let Some(face) = slot.get() {
            return Ok(face.clone());
        }
        let parsed = FontFace::parse_static_with_digest_and_budget(
            BUNDLED[index],
            BUNDLED_SHA256[index],
            self.bundled_budget,
        )?;
        let _ = slot.set(parsed.clone());
        Ok(slot.get().cloned().unwrap_or(parsed))
    }

    fn cached_bytes(&self) -> usize {
        let mut total = self.external_cache.resident_bytes();
        for face in self
            .bundled_slots
            .iter()
            .filter_map(OnceLock::get)
            .chain(self.external_faces.values())
        {
            if let Ok(cache) = face.inner.shaping_cache.lock() {
                total = total.saturating_add(cache.current_bytes());
            }
            if let Ok(cache) = face.inner.bitmap_cache.lock() {
                total = total.saturating_add(cache.current_bytes());
            }
        }
        total
    }

    fn trim_caches_to_fraction(&self, retain_fraction: f64) -> usize {
        let mut freed = self.external_cache.trim_to_fraction(retain_fraction);
        for face in self
            .bundled_slots
            .iter()
            .filter_map(OnceLock::get)
            .chain(self.external_faces.values())
        {
            if let Ok(mut cache) = face.inner.shaping_cache.lock() {
                freed = freed.saturating_add(cache.trim_to_fraction(retain_fraction));
            }
            if let Ok(mut cache) = face.inner.bitmap_cache.lock() {
                freed = freed.saturating_add(cache.trim_to_fraction(retain_fraction));
            }
        }
        freed
    }
}

impl EvictionParticipant for FontBookInner {
    fn resident_bytes(&self) -> usize {
        self.cached_bytes()
    }

    fn trim_to_fraction(&self, retain_fraction: f64) -> usize {
        self.trim_caches_to_fraction(retain_fraction)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FontBook {
    inner: Arc<FontBookInner>,
}

pub struct GlyphBitmap {
    pub width: usize,
    pub height: usize,
    pub left: i32,
    pub bottom: i32,
    pub coverage: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedGlyphBitmap {
    pub width: usize,
    pub height: usize,
    pub left: i32,
    pub bottom: i32,
    pub coverage: Arc<[u8]>,
}

impl From<&CachedGlyphBitmap> for GlyphBitmap {
    fn from(value: &CachedGlyphBitmap) -> Self {
        Self {
            width: value.width,
            height: value.height,
            left: value.left,
            bottom: value.bottom,
            coverage: value.coverage.to_vec(),
        }
    }
}

enum ShapingBacking<'a> {
    Static(Box<rustybuzz::Face<'a>>),
    Pinned(SlruHandle<String, LoadedFontData>),
}

pub struct ShapingSession<'a> {
    font: &'a FontFace,
    backing: ShapingBacking<'a>,
}

impl<'a> ShapingSession<'a> {
    pub fn shape(&self, text: &str, size: f32) -> Result<ShapedText, DocsightError> {
        self.shape_cached(text, size)
            .map(|shaped| ShapedText::from(&shaped))
    }

    pub fn shape_cached(&self, text: &str, size: f32) -> Result<CachedShapedText, DocsightError> {
        self.shape_cached_internal(text, size, None)
    }

    pub fn shape_cached_with_direction(
        &self,
        text: &str,
        size: f32,
        rtl: bool,
    ) -> Result<CachedShapedText, DocsightError> {
        self.shape_cached_internal(text, size, Some(rtl))
    }

    pub fn shape_with_direction(
        &self,
        text: &str,
        size: f32,
        rtl: bool,
    ) -> Result<ShapedText, DocsightError> {
        self.shape_cached_with_direction(text, size, rtl)
            .map(|shaped| ShapedText::from(&shaped))
    }

    fn shape_cached_internal(
        &self,
        text: &str,
        size: f32,
        rtl: Option<bool>,
    ) -> Result<CachedShapedText, DocsightError> {
        validate_shape_request(text, size)?;
        if text.is_empty() {
            return Ok(self.font.empty_shaped(size));
        }
        let key = ShapingKey {
            size_bits: canonical_f32_bits(size),
            symbol_encoding: self.font.unicode_symbol_encoding,
            rtl,
            text: text.into(),
        };
        if let Some(cached) = lock_cache(&self.font.inner.shaping_cache)?
            .get(&key)
            .cloned()
        {
            return Ok(cached);
        }
        let shaped = match &self.backing {
            ShapingBacking::Static(face) => self.font.shape_with_face(face, text, size, rtl)?,
            ShapingBacking::Pinned(handle) => {
                let face = rustybuzz::Face::from_slice(handle.bytes.as_slice(), 0)
                    .ok_or_else(|| font_error("validated font could not be reopened"))?;
                self.font.shape_with_face(&face, text, size, rtl)?
            }
        };
        let entry_bytes = shaping_entry_bytes(&key, &shaped);
        let mut cache = lock_cache(&self.font.inner.shaping_cache)?;
        if let Some(existing) = cache.get(&key).cloned() {
            return Ok(existing);
        }
        cache.insert(key, shaped.clone(), entry_bytes);
        Ok(shaped)
    }
}

fn font_error(message: impl Into<String>) -> DocsightError {
    DocsightError::BackendFailure {
        backend: "docsight-fonts".to_owned(),
        message: message.into(),
    }
}

fn lock_cache<T>(mutex: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>, DocsightError> {
    mutex
        .lock()
        .map_err(|_| font_error("font cache lock is poisoned"))
}

fn format_sha256_hex(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = [0_u8; 64];
    for (index, byte) in bytes.iter().enumerate() {
        output[index * 2] = HEX[usize::from(byte >> 4)];
        output[index * 2 + 1] = HEX[usize::from(byte & 0x0f)];
    }
    std::str::from_utf8(&output).map_or_else(|_| String::new(), str::to_owned)
}

fn canonical_f32_bits(value: f32) -> u32 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

fn validate_shape_request(_text: &str, size: f32) -> Result<(), DocsightError> {
    if !size.is_finite() || size <= 0.0 {
        return Err(font_error("font size must be finite and greater than 0 pt"));
    }
    Ok(())
}

fn shaping_entry_bytes(key: &ShapingKey, value: &CachedShapedText) -> usize {
    key.text
        .len()
        .saturating_add(
            value
                .glyphs
                .len()
                .saturating_mul(std::mem::size_of::<Glyph>()),
        )
        .saturating_add(std::mem::size_of::<ShapingKey>())
        .saturating_add(std::mem::size_of::<CachedShapedText>())
        .saturating_add(64)
}

fn bitmap_entry_bytes(bitmap: &CachedGlyphBitmap) -> usize {
    bitmap
        .coverage
        .len()
        .saturating_add(std::mem::size_of::<CachedGlyphBitmap>())
        .saturating_add(std::mem::size_of::<BitmapKey>())
        .saturating_add(64)
}

fn select_family_name(face: &rustybuzz::Face<'_>) -> Option<String> {
    let mut best: Option<((u8, u8, u16, usize), String)> = None;
    for (index, name) in face.names().into_iter().enumerate() {
        let name_rank = match name.name_id {
            16 => 0_u8,
            1 => 1_u8,
            _ => continue,
        };
        let Some(value) = name.to_string().filter(|value| !value.is_empty()) else {
            continue;
        };
        let platform_rank = match (name.platform_id, name.encoding_id, name.language_id) {
            (rustybuzz::ttf_parser::PlatformId::Windows, 1, 0x0409) => 0_u8,
            (rustybuzz::ttf_parser::PlatformId::Unicode, _, _) => 1_u8,
            (rustybuzz::ttf_parser::PlatformId::Windows, 1, _) => 2_u8,
            (rustybuzz::ttf_parser::PlatformId::Windows, _, _) => 3_u8,
            (rustybuzz::ttf_parser::PlatformId::Macintosh, _, _) => 4_u8,
            _ => 5_u8,
        };
        let rank = (name_rank, platform_rank, name.language_id, index);
        if best.as_ref().is_none_or(|(current, _)| rank < *current) {
            best = Some((rank, value));
        }
    }
    best.map(|(_, value)| value)
}

fn build_covered_ranges(face: &rustybuzz::Face<'_>) -> Vec<(u32, u32)> {
    let Some(cmap) = face.tables().cmap else {
        return Vec::new();
    };
    let mut points = Vec::new();
    for subtable in cmap.subtables {
        if !subtable.is_unicode() {
            continue;
        }
        subtable.codepoints(|code_point| {
            if subtable.glyph_index(code_point).is_some() {
                points.push(code_point);
            }
        });
    }
    if points.is_empty() {
        return Vec::new();
    }
    points.sort_unstable();
    points.dedup();
    let mut ranges = Vec::new();
    let mut start = points[0];
    let mut end = points[0];
    for point in points.into_iter().skip(1) {
        if point == end.saturating_add(1) {
            end = point;
        } else {
            ranges.push((start, end));
            start = point;
            end = point;
        }
    }
    ranges.push((start, end));
    ranges
}

fn ranges_contain(ranges: &[(u32, u32)], code_point: u32) -> bool {
    let index = ranges.partition_point(|&(start, _)| start <= code_point);
    index > 0 && ranges[index - 1].1 >= code_point
}

pub fn set_font_dir_override(directory: &Path) -> Result<(), DocsightError> {
    if let Some(existing) = FONT_DIR_OVERRIDE.get() {
        if existing == directory {
            return Ok(());
        }
        return Err(DocsightError::InvalidArgument {
            message: "font directory override was already configured".to_owned(),
        });
    }
    let metadata = std::fs::metadata(directory).map_err(|source| DocsightError::Io {
        path: directory.to_path_buf(),
        source,
    })?;
    if !metadata.is_dir() {
        return Err(DocsightError::InvalidArgument {
            message: format!("font directory {} is not a directory", directory.display()),
        });
    }
    let _ = FONT_DIR_OVERRIDE.set(directory.to_path_buf());
    Ok(())
}

fn configured_font_dir() -> Option<PathBuf> {
    FONT_DIR_OVERRIDE
        .get()
        .cloned()
        .or_else(|| std::env::var_os(FONT_DIR_ENV).map(PathBuf::from))
}

struct ParsedFaceMetrics {
    family: String,
    bold: bool,
    italic: bool,
    units_per_em: f32,
    ascent: f32,
    descent: f32,
    line_gap: f32,
    underline_metrics: Option<(f32, f32)>,
    unicode_symbol_encoding: bool,
}

fn extract_face_metrics(bytes: &[u8]) -> Result<ParsedFaceMetrics, DocsightError> {
    let face = rustybuzz::Face::from_slice(bytes, 0)
        .ok_or_else(|| font_error("font is not a valid OpenType face"))?;
    let family =
        select_family_name(&face).ok_or_else(|| font_error("font has no Unicode family name"))?;
    let unicode_symbol_encoding = family.eq_ignore_ascii_case("Symbol")
        && !face.tables().cmap.is_some_and(|table| {
            table.subtables.into_iter().any(|subtable| {
                subtable.platform_id == rustybuzz::ttf_parser::PlatformId::Windows
                    && subtable.encoding_id == 0
            })
        });
    let bold = face.is_bold();
    let italic = face.is_italic();
    let units_per_em = face.units_per_em() as f32;
    if !units_per_em.is_finite() || units_per_em <= 0.0 {
        return Err(font_error("font has invalid units per em"));
    }
    let ascent = face.ascender() as f32;
    let descent = -face.descender() as f32;
    let line_gap = face.line_gap() as f32;
    let underline_metrics = face
        .underline_metrics()
        .map(|metrics| (-metrics.position as f32, metrics.thickness as f32));
    Ok(ParsedFaceMetrics {
        family,
        bold,
        italic,
        units_per_em,
        ascent,
        descent,
        line_gap,
        underline_metrics,
        unicode_symbol_encoding,
    })
}

fn read_sfnt_header_subset(
    source: &dyn ByteSource,
    max_font_bytes: u64,
) -> Result<Vec<u8>, DocsightError> {
    let file_len = source.len();
    if file_len < 12 {
        return Err(font_error("font file is truncated"));
    }
    let mut header = [0_u8; 12];
    source
        .read_exact_at(0, &mut header)
        .map_err(|error| font_error(format!("failed to read font header: {error}")))?;
    let base_offset = if &header[0..4] == b"ttcf" {
        let num_fonts = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
        if num_fonts == 0 {
            return Err(font_error("font collection contains no faces"));
        }
        let mut first_offset_buf = [0_u8; 4];
        source
            .read_exact_at(12, &mut first_offset_buf)
            .map_err(|error| font_error(format!("failed to read TTC offset: {error}")))?;
        let offset = u64::from(u32::from_be_bytes(first_offset_buf));
        if offset.checked_add(12).is_none_or(|end| end > file_len) {
            return Err(font_error("font collection offset is out of bounds"));
        }
        source
            .read_exact_at(offset, &mut header)
            .map_err(|error| font_error(format!("failed to read TTC face header: {error}")))?;
        offset
    } else {
        0_u64
    };
    let sfnt_tag = &header[0..4];
    let valid_sfnt = sfnt_tag == [0x00, 0x01, 0x00, 0x00]
        || sfnt_tag == b"OTTO"
        || sfnt_tag == b"true"
        || sfnt_tag == b"typ1";
    if !valid_sfnt {
        return Err(font_error("font is not a valid OpenType face"));
    }
    let num_tables = usize::from(u16::from_be_bytes([header[4], header[5]]));
    if num_tables == 0 {
        return Err(font_error("font contains no SFNT tables"));
    }
    let dir_len = num_tables
        .checked_mul(16)
        .ok_or_else(|| font_error("font table directory overflow"))?;
    let dir_offset = base_offset
        .checked_add(12)
        .ok_or_else(|| font_error("font table directory offset overflow"))?;
    if dir_offset
        .checked_add(dir_len as u64)
        .is_none_or(|end| end > file_len)
    {
        return Err(font_error("font table directory exceeds file length"));
    }
    let mut dir_bytes = vec![0_u8; dir_len];
    source
        .read_exact_at(dir_offset, &mut dir_bytes)
        .map_err(|error| font_error(format!("failed to read font table directory: {error}")))?;

    let mut selected: Vec<([u8; 4], u64, usize)> = Vec::new();
    let mut sum_src_bytes = 0_u64;
    for entry in dir_bytes.chunks_exact(16) {
        let tag = [entry[0], entry[1], entry[2], entry[3]];
        let table_offset = u64::from(u32::from_be_bytes([
            entry[8], entry[9], entry[10], entry[11],
        ]));
        let table_len = u64::from(u32::from_be_bytes([
            entry[12], entry[13], entry[14], entry[15],
        ]));
        if table_offset
            .checked_add(table_len)
            .is_none_or(|end| end > file_len)
        {
            return Err(font_error("font table extends beyond file length"));
        }
        if matches!(
            &tag,
            b"head" | b"hhea" | b"maxp" | b"OS/2" | b"name" | b"post" | b"cmap"
        ) {
            if selected.iter().any(|(existing, _, _)| *existing == tag) {
                return Err(font_error("font contains duplicate metadata tables"));
            }
            sum_src_bytes = sum_src_bytes
                .checked_add(table_len)
                .ok_or_else(|| font_error("font metadata byte count overflow"))?;
            if sum_src_bytes > file_len || sum_src_bytes > max_font_bytes {
                return Err(DocsightError::ResourceLimit {
                    resource: "font bytes".to_owned(),
                    limit: max_font_bytes.min(file_len),
                });
            }
            let len_usize = usize::try_from(table_len)
                .map_err(|_| font_error("font metadata table exceeds usize"))?;
            selected.push((tag, table_offset, len_usize));
        }
    }
    if selected.is_empty() {
        return Err(font_error("font contains no metadata tables"));
    }
    let mut source_ranges: Vec<(u64, u64)> = selected
        .iter()
        .filter(|(_, _, len)| *len > 0)
        .map(|(_, offset, len)| (*offset, offset.saturating_add(*len as u64)))
        .collect();
    source_ranges.sort_unstable_by_key(|(start, _)| *start);
    for pair in source_ranges.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(font_error("font metadata tables overlap in source file"));
        }
    }
    selected.sort_by_key(|(tag, _, _)| *tag);

    let out_count = u16::try_from(selected.len())
        .map_err(|_| font_error("font metadata table count exceeds u16"))?;
    let header_len = 12_usize
        .checked_add(
            selected
                .len()
                .checked_mul(16)
                .ok_or_else(|| font_error("reconstructed SFNT header overflow"))?,
        )
        .ok_or_else(|| font_error("reconstructed SFNT header overflow"))?;
    let mut compact = Vec::with_capacity(header_len);
    compact.extend_from_slice(sfnt_tag);
    compact.extend_from_slice(&out_count.to_be_bytes());
    let mut max_pow2 = 1_u16;
    let mut entry_selector = 0_u16;
    while max_pow2.saturating_mul(2) <= out_count {
        max_pow2 *= 2;
        entry_selector += 1;
    }
    let search_range = max_pow2.saturating_mul(16);
    let range_shift = out_count.saturating_mul(16).saturating_sub(search_range);
    compact.extend_from_slice(&search_range.to_be_bytes());
    compact.extend_from_slice(&entry_selector.to_be_bytes());
    compact.extend_from_slice(&range_shift.to_be_bytes());

    let max_padding = (selected.len() as u64).saturating_mul(3);
    let max_compact_bytes = file_len
        .min(max_font_bytes)
        .checked_add(max_padding)
        .ok_or_else(|| font_error("reconstructed SFNT size overflow"))?;
    let mut next_offset = header_len;
    let mut data_ranges = Vec::with_capacity(selected.len());
    for &(tag, src_offset, len) in &selected {
        let out_offset = u32::try_from(next_offset)
            .map_err(|_| font_error("reconstructed SFNT table offset overflow"))?;
        let out_len = u32::try_from(len)
            .map_err(|_| font_error("reconstructed SFNT table length overflow"))?;
        compact.extend_from_slice(&tag);
        compact.extend_from_slice(&0_u32.to_be_bytes());
        compact.extend_from_slice(&out_offset.to_be_bytes());
        compact.extend_from_slice(&out_len.to_be_bytes());
        let padded = len
            .checked_add(3)
            .map(|value| value & !3)
            .ok_or_else(|| font_error("reconstructed SFNT table padding overflow"))?;
        next_offset = next_offset
            .checked_add(padded)
            .ok_or_else(|| font_error("reconstructed SFNT size overflow"))?;
        if (next_offset as u64) > max_compact_bytes {
            return Err(DocsightError::ResourceLimit {
                resource: "font bytes".to_owned(),
                limit: max_font_bytes.min(file_len),
            });
        }
        data_ranges.push((src_offset, len, padded));
    }
    compact
        .try_reserve_exact(next_offset.saturating_sub(compact.len()))
        .map_err(|_| font_error("font metadata buffer allocation failed"))?;
    for (src_offset, len, padded) in data_ranges {
        let start = compact.len();
        compact.resize(start + len, 0);
        source
            .read_exact_at(src_offset, &mut compact[start..start + len])
            .map_err(|error| font_error(format!("failed to read font metadata table: {error}")))?;
        if padded > len {
            compact.resize(start + padded, 0);
        }
    }
    Ok(compact)
}

impl FontFace {
    pub fn is_static(&self) -> bool {
        matches!(self.inner.storage, FontStorage::Static(_))
    }

    pub fn is_loaded(&self) -> bool {
        match &self.inner.storage {
            FontStorage::Static(_) => true,
            FontStorage::Owned(_) => true,
            FontStorage::Lazy {
                cache_key, cache, ..
            } => cache.contains_key(cache_key),
        }
    }

    fn acquire_data(&self) -> Result<FaceDataGuard<'_>, DocsightError> {
        match &self.inner.storage {
            FontStorage::Static(data) => Ok(FaceDataGuard::Borrowed(data)),
            FontStorage::Owned(data) => Ok(FaceDataGuard::Borrowed(data)),
            FontStorage::Lazy {
                source,
                size_bytes,
                cache_key,
                cache,
            } => {
                if let Some(handle) = cache.get_pinned(cache_key) {
                    return Ok(FaceDataGuard::Pinned(handle));
                }
                let expected_len = usize::try_from(*size_bytes)
                    .map_err(|_| font_error("font file exceeds addressable memory"))?;
                let mut bytes = Vec::new();
                bytes
                    .try_reserve_exact(expected_len)
                    .map_err(|_| font_error("font buffer allocation failed"))?;
                bytes.resize(expected_len, 0);
                source
                    .read_exact_at(0, &mut bytes)
                    .map_err(|error| font_error(format!("failed to read font bytes: {error}")))?;
                let actual_sha256 = format_sha256_hex(&Sha256::digest(&bytes).into());
                if actual_sha256 != self.sha256 {
                    return Err(DocsightError::VerificationFailed {
                        message: format!(
                            "external font {} changed after directory scan",
                            self.family
                        ),
                    });
                }
                let data = Arc::new(LoadedFontData::new(FontBytes::Owned(Arc::from(bytes))));
                Ok(FaceDataGuard::Pinned(cache.insert_or_pin(
                    cache_key.clone(),
                    data,
                    expected_len,
                )))
            }
        }
    }

    pub fn decoded_text(&self, text: &str) -> Result<String, DocsightError> {
        text.chars()
            .map(|character| self.decode_character(character))
            .collect()
    }

    fn decode_character(&self, character: char) -> Result<char, DocsightError> {
        if self.unicode_symbol_encoding && (0xf000..=0xf0ff).contains(&u32::from(character)) {
            decode_symbol_character(character)
        } else {
            Ok(character)
        }
    }

    pub fn ascent(&self, size: f32) -> Result<f32, DocsightError> {
        validate_shape_request("", size)?;
        Ok(self.inner.ascent * (size / self.inner.units_per_em))
    }

    pub fn underline_metrics(&self, size: f32) -> Result<(f32, f32), DocsightError> {
        let (position, thickness) =
            self.inner
                .underline_metrics
                .ok_or_else(|| DocsightError::UnsupportedFeature {
                    feature: format!("font {} has no underline metrics", self.family),
                })?;
        let scale = size / self.inner.units_per_em;
        Ok((position * scale, thickness * scale))
    }

    pub fn has_glyph(&self, character: char) -> Result<bool, DocsightError> {
        let data = self.acquire_data()?;
        let ranges = data.covered_ranges()?;
        Ok(ranges_contain(
            ranges,
            u32::from(self.decode_character(character)?),
        ))
    }

    pub fn glyph_coverage(&self, text: &str) -> Result<(u64, u64), DocsightError> {
        let data = self.acquire_data()?;
        let ranges = data.covered_ranges()?;
        let mut total = 0_u64;
        let mut covered = 0_u64;
        for character in text.chars().filter(|character| !character.is_control()) {
            total += 1;
            covered += u64::from(ranges_contain(
                ranges,
                u32::from(self.decode_character(character)?),
            ));
        }
        Ok((covered, total))
    }

    pub fn parse_bytes(bytes: Arc<[u8]>) -> Result<Self, DocsightError> {
        Self::parse_owned_with_digest_and_budget(bytes, None, FontCacheBudget::bundled_default())
    }

    pub fn parse_sfnt_source(
        source: Arc<dyn ByteSource>,
        max_font_bytes: Option<u64>,
    ) -> Result<Self, DocsightError> {
        let mut budget = FontCacheBudget::bundled_default();
        budget.max_font_bytes = max_font_bytes;
        let cache = SlruCache::new(
            max_font_bytes
                .and_then(|limit| usize::try_from(limit).ok())
                .unwrap_or(usize::MAX),
        );
        Self::from_lazy_source(source, cache, budget)
    }

    #[cfg(test)]
    fn parse(bytes: Arc<[u8]>) -> Result<Self, DocsightError> {
        let budget = FontCacheBudget::effective()?;
        Self::parse_owned_with_digest_and_budget(bytes, None, budget)
    }

    fn parse_static_with_digest_and_budget(
        bytes: &'static [u8],
        precomputed_digest: [u8; 32],
        budget: FontCacheBudget,
    ) -> Result<Self, DocsightError> {
        if let Some(limit) = budget.max_font_bytes
            && bytes.len() as u64 > limit
        {
            return Err(DocsightError::ResourceLimit {
                resource: "font bytes".to_owned(),
                limit,
            });
        }
        let metrics = extract_face_metrics(bytes)?;
        let sha256 = format_sha256_hex(&precomputed_digest);
        Ok(Self {
            inner: Arc::new(FontFaceInner {
                storage: FontStorage::Static(LoadedFontData::new(FontBytes::Static(bytes))),
                units_per_em: metrics.units_per_em,
                ascent: metrics.ascent,
                descent: metrics.descent,
                line_gap: metrics.line_gap,
                underline_metrics: metrics.underline_metrics,
                max_raster_pixels: budget.max_raster_pixels,
                max_memory_bytes: budget.max_memory_bytes,
                shaping_cache: Mutex::new(ByteLru::new(
                    budget.shaping_cache_bytes.unwrap_or(usize::MAX),
                )),
                bitmap_cache: Mutex::new(ByteLru::new(
                    budget.glyph_cache_bytes.unwrap_or(usize::MAX),
                )),
            }),
            family: metrics.family,
            bold: metrics.bold,
            italic: metrics.italic,
            sha256,
            unicode_symbol_encoding: metrics.unicode_symbol_encoding,
        })
    }

    fn parse_owned_with_digest_and_budget(
        bytes: Arc<[u8]>,
        precomputed_digest: Option<[u8; 32]>,
        budget: FontCacheBudget,
    ) -> Result<Self, DocsightError> {
        if let Some(limit) = budget.max_font_bytes
            && bytes.len() as u64 > limit
        {
            return Err(DocsightError::ResourceLimit {
                resource: "font bytes".to_owned(),
                limit,
            });
        }
        let metrics = extract_face_metrics(&bytes)?;
        let digest = match precomputed_digest {
            Some(digest) => digest,
            None => Sha256::digest(&bytes).into(),
        };
        let sha256 = format_sha256_hex(&digest);
        Ok(Self {
            inner: Arc::new(FontFaceInner {
                storage: FontStorage::Owned(LoadedFontData::new(FontBytes::Owned(bytes))),
                units_per_em: metrics.units_per_em,
                ascent: metrics.ascent,
                descent: metrics.descent,
                line_gap: metrics.line_gap,
                underline_metrics: metrics.underline_metrics,
                max_raster_pixels: budget.max_raster_pixels,
                max_memory_bytes: budget.max_memory_bytes,
                shaping_cache: Mutex::new(ByteLru::new(
                    budget.shaping_cache_bytes.unwrap_or(usize::MAX),
                )),
                bitmap_cache: Mutex::new(ByteLru::new(
                    budget.glyph_cache_bytes.unwrap_or(usize::MAX),
                )),
            }),
            family: metrics.family,
            bold: metrics.bold,
            italic: metrics.italic,
            sha256,
            unicode_symbol_encoding: metrics.unicode_symbol_encoding,
        })
    }

    fn from_lazy_source(
        source: Arc<dyn ByteSource>,
        cache: SlruCache<String, LoadedFontData>,
        budget: FontCacheBudget,
    ) -> Result<Self, DocsightError> {
        let size_bytes = source.len();
        if let Some(limit) = budget.max_font_bytes
            && size_bytes > limit
        {
            return Err(DocsightError::ResourceLimit {
                resource: "font bytes".to_owned(),
                limit,
            });
        }
        let header_subset =
            read_sfnt_header_subset(&*source, budget.max_font_bytes.unwrap_or(u64::MAX))?;
        let metrics = extract_face_metrics(&header_subset)?;
        drop(header_subset);
        let sha256 = source
            .stream_sha256_hex()
            .map_err(|error| DocsightError::Io {
                path: source
                    .path()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("<font-source>")),
                source: error,
            })?;
        Ok(Self {
            inner: Arc::new(FontFaceInner {
                storage: FontStorage::Lazy {
                    source,
                    size_bytes,
                    cache_key: sha256.clone(),
                    cache,
                },
                units_per_em: metrics.units_per_em,
                ascent: metrics.ascent,
                descent: metrics.descent,
                line_gap: metrics.line_gap,
                underline_metrics: metrics.underline_metrics,
                max_raster_pixels: budget.max_raster_pixels,
                max_memory_bytes: budget.max_memory_bytes,
                shaping_cache: Mutex::new(ByteLru::new(
                    budget.shaping_cache_bytes.unwrap_or(usize::MAX),
                )),
                bitmap_cache: Mutex::new(ByteLru::new(
                    budget.glyph_cache_bytes.unwrap_or(usize::MAX),
                )),
            }),
            family: metrics.family,
            bold: metrics.bold,
            italic: metrics.italic,
            sha256,
            unicode_symbol_encoding: metrics.unicode_symbol_encoding,
        })
    }

    pub fn shaping_session(&self) -> Result<ShapingSession<'_>, DocsightError> {
        let backing = match self.acquire_data()? {
            FaceDataGuard::Borrowed(data) => {
                let face = rustybuzz::Face::from_slice(data.bytes.as_slice(), 0)
                    .ok_or_else(|| font_error("validated font could not be reopened"))?;
                ShapingBacking::Static(Box::new(face))
            }
            FaceDataGuard::Pinned(handle) => ShapingBacking::Pinned(handle),
        };
        Ok(ShapingSession {
            font: self,
            backing,
        })
    }

    fn empty_shaped(&self, size: f32) -> CachedShapedText {
        let scale = size / self.inner.units_per_em;
        CachedShapedText {
            glyphs: Arc::from([]),
            width: 0.0,
            ascent: self.inner.ascent * scale,
            descent: self.inner.descent * scale,
            line_gap: self.inner.line_gap * scale,
        }
    }

    pub fn shape(&self, text: &str, size: f32) -> Result<ShapedText, DocsightError> {
        self.shape_cached(text, size)
            .map(|shaped| ShapedText::from(&shaped))
    }

    pub fn shape_cached(&self, text: &str, size: f32) -> Result<CachedShapedText, DocsightError> {
        self.shape_cached_internal(text, size, None)
    }

    pub fn shape_cached_with_direction(
        &self,
        text: &str,
        size: f32,
        rtl: bool,
    ) -> Result<CachedShapedText, DocsightError> {
        self.shape_cached_internal(text, size, Some(rtl))
    }

    fn shape_cached_internal(
        &self,
        text: &str,
        size: f32,
        rtl: Option<bool>,
    ) -> Result<CachedShapedText, DocsightError> {
        validate_shape_request(text, size)?;
        if text.is_empty() {
            return Ok(self.empty_shaped(size));
        }
        let key = ShapingKey {
            size_bits: canonical_f32_bits(size),
            symbol_encoding: self.unicode_symbol_encoding,
            rtl,
            text: text.into(),
        };
        if let Some(cached) = lock_cache(&self.inner.shaping_cache)?.get(&key).cloned() {
            return Ok(cached);
        }
        let data = self.acquire_data()?;
        let face = rustybuzz::Face::from_slice(data.bytes.as_slice(), 0)
            .ok_or_else(|| font_error("validated font could not be reopened"))?;
        let shaped = self.shape_with_face(&face, text, size, rtl)?;
        let entry_bytes = shaping_entry_bytes(&key, &shaped);
        let mut cache = lock_cache(&self.inner.shaping_cache)?;
        if let Some(existing) = cache.get(&key).cloned() {
            return Ok(existing);
        }
        cache.insert(key, shaped.clone(), entry_bytes);
        Ok(shaped)
    }

    fn shape_with_face(
        &self,
        face: &rustybuzz::Face<'_>,
        text: &str,
        size: f32,
        rtl: Option<bool>,
    ) -> Result<CachedShapedText, DocsightError> {
        let scale = size / self.inner.units_per_em;
        let mut decoded = String::with_capacity(text.len());
        let mut source_offsets = Vec::with_capacity(text.len());
        for (offset, character) in text.char_indices() {
            let character = self.decode_character(character)?;
            source_offsets.extend(std::iter::repeat_n(offset, character.len_utf8()));
            decoded.push(character);
        }
        let shaped = SHAPE_BUFFER.with(|slot| {
            let mut buffer = slot.borrow_mut().take().unwrap_or_default();
            buffer.push_str(&decoded);
            buffer.guess_segment_properties();
            if let Some(is_rtl) = rtl {
                buffer.set_direction(if is_rtl {
                    rustybuzz::Direction::RightToLeft
                } else {
                    rustybuzz::Direction::LeftToRight
                });
            }
            rustybuzz::shape(face, &[], buffer)
        });
        let result = (|| -> Result<CachedShapedText, DocsightError> {
            let mut x = 0.0;
            let mut glyphs = Vec::with_capacity(shaped.len());
            for (info, position) in shaped.glyph_infos().iter().zip(shaped.glyph_positions()) {
                let id = u16::try_from(info.glyph_id)
                    .map_err(|_| font_error("shaper returned a glyph outside OpenType bounds"))?;
                let source_offset = *source_offsets
                    .get(info.cluster as usize)
                    .ok_or_else(|| font_error("shaper cluster exceeds source text"))?;
                if id == 0
                    && text
                        .get(source_offset..)
                        .and_then(|value| value.chars().next())
                        .is_some_and(|character| !character.is_control())
                {
                    return Err(DocsightError::UnsupportedFeature {
                        feature: format!(
                            "font {} has no glyph for {:?} at UTF-8 offset {}",
                            self.family,
                            text.get(source_offset..)
                                .and_then(|value| value.chars().next()),
                            source_offset
                        ),
                    });
                }
                let advance = position.x_advance as f32 * scale;
                glyphs.push(Glyph {
                    id,
                    cluster: u32::try_from(source_offset)
                        .map_err(|_| font_error("font cluster exceeds source bounds"))?,
                    x: x + position.x_offset as f32 * scale,
                    y: position.y_offset as f32 * scale,
                    advance,
                });
                x += advance;
            }
            Ok(CachedShapedText {
                glyphs: Arc::from(glyphs),
                width: x,
                ascent: self.inner.ascent * scale,
                descent: self.inner.descent * scale,
                line_gap: self.inner.line_gap * scale,
            })
        })();
        let cleared = shaped.clear();
        SHAPE_BUFFER.with(|slot| {
            *slot.borrow_mut() = Some(cleared);
        });
        result
    }

    pub fn rasterize(&self, id: u16, pixels_per_em: f32) -> Result<GlyphBitmap, DocsightError> {
        self.rasterizer()?.rasterize(id, pixels_per_em)
    }

    pub fn rasterize_cached(
        &self,
        id: u16,
        pixels_per_em: f32,
    ) -> Result<Arc<CachedGlyphBitmap>, DocsightError> {
        self.rasterizer()?.rasterize_cached(id, pixels_per_em)
    }

    pub fn rasterizer(&self) -> Result<RasterFont, DocsightError> {
        let data = self.acquire_data()?;
        Ok(RasterFont {
            bytes: data.bytes.clone(),
            inner: Arc::clone(&self.inner),
        })
    }

    #[cfg(test)]
    fn shares_rasterizer(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

pub struct RasterFont {
    bytes: FontBytes,
    inner: Arc<FontFaceInner>,
}

impl RasterFont {
    pub fn rasterize(&self, id: u16, pixels_per_em: f32) -> Result<GlyphBitmap, DocsightError> {
        self.rasterize_cached(id, pixels_per_em)
            .map(|bitmap| GlyphBitmap::from(bitmap.as_ref()))
    }

    pub fn rasterize_cached(
        &self,
        id: u16,
        pixels_per_em: f32,
    ) -> Result<Arc<CachedGlyphBitmap>, DocsightError> {
        if !pixels_per_em.is_finite() || pixels_per_em < 0.0 {
            return Err(font_error(
                "glyph raster size must be finite and non-negative",
            ));
        }
        let key = BitmapKey {
            glyph_id: id,
            size_bits: canonical_f32_bits(pixels_per_em),
        };
        if let Some(cached) = lock_cache(&self.inner.bitmap_cache)?.get(&key).cloned() {
            return Ok(cached);
        }
        let bitmap = Arc::new(raster::rasterize_glyph(
            self.bytes.as_slice(),
            id,
            pixels_per_em,
            self.inner.units_per_em,
            self.inner.max_raster_pixels,
            self.inner.max_memory_bytes,
        )?);
        let entry_bytes = bitmap_entry_bytes(&bitmap);
        let mut cache = lock_cache(&self.inner.bitmap_cache)?;
        if let Some(existing) = cache.get(&key).cloned() {
            return Ok(existing);
        }
        cache.insert(key, Arc::clone(&bitmap), entry_bytes);
        Ok(bitmap)
    }
}

impl FontBook {
    fn build_bundled(normalized: bool) -> Result<Self, DocsightError> {
        Self::build_bundled_with_budget(normalized, FontCacheBudget::bundled_default())
    }

    fn build_bundled_with_budget(
        normalized: bool,
        cache_budget: FontCacheBudget,
    ) -> Result<Self, DocsightError> {
        let bundled_budget = FontCacheBudget {
            max_font_bytes: None,
            max_font_files: None,
            font_cache_bytes: cache_budget.font_cache_bytes,
            shaping_cache_bytes: cache_budget.shaping_cache_bytes,
            glyph_cache_bytes: cache_budget.glyph_cache_bytes,
            max_raster_pixels: cache_budget.max_raster_pixels,
            max_memory_bytes: cache_budget.max_memory_bytes,
        };
        let bundled_slots = (0..BUNDLED.len())
            .map(|_| OnceLock::new())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let inner = FontBookInner {
            bundled_slots,
            bundled_budget,
            has_bundled: true,
            external_faces: BTreeMap::new(),
            normalized,
            external_files: BTreeMap::new(),
            external_keys: BTreeSet::new(),
            external_cache: SlruCache::new(cache_budget.font_cache_bytes.unwrap_or(usize::MAX)),
            fingerprint: OnceLock::new(),
        };
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    #[cfg(test)]
    fn materialized_bundled_face_count(&self) -> usize {
        self.inner
            .bundled_slots
            .iter()
            .filter(|slot| slot.get().is_some())
            .count()
    }

    pub fn bundled_shared() -> Result<Arc<Self>, DocsightError> {
        if let Some(book) = BUNDLED_BOOK.get() {
            return Ok(Arc::clone(book));
        }
        let built = Arc::new(Self::build_bundled(false)?);
        let _ = BUNDLED_BOOK.set(Arc::clone(&built));
        Ok(BUNDLED_BOOK.get().map(Arc::clone).unwrap_or(built))
    }

    pub fn bundled() -> Result<Self, DocsightError> {
        Self::bundled_shared().map(|book| Self::clone(book.as_ref()))
    }

    pub fn normalized_shared() -> Result<Arc<Self>, DocsightError> {
        let budget = FontCacheBudget::effective()?;
        if let Some(directory) = configured_font_dir() {
            return Self::normalized_with_dir_and_limits(&directory, budget).map(Arc::new);
        }
        if budget.has_bundled_overrides() {
            return Self::build_bundled_with_budget(true, budget).map(Arc::new);
        }
        if let Some(book) = NORMALIZED_BOOK.get() {
            return Ok(Arc::clone(book));
        }
        let built = Arc::new(Self::build_bundled(true)?);
        let _ = NORMALIZED_BOOK.set(Arc::clone(&built));
        Ok(NORMALIZED_BOOK.get().map(Arc::clone).unwrap_or(built))
    }

    pub fn normalized() -> Result<Self, DocsightError> {
        Self::normalized_shared().map(|book| Self::clone(book.as_ref()))
    }

    pub fn normalized_with_budget(budget: &ResourceBudget) -> Result<Self, DocsightError> {
        budget.validate()?;
        let cache_budget = FontCacheBudget::from_budget(budget);
        if let Some(directory) = configured_font_dir() {
            return Self::normalized_with_dir_and_limits(&directory, cache_budget);
        }
        if !cache_budget.has_bundled_overrides() {
            if let Some(book) = NORMALIZED_BOOK.get() {
                return Ok(Self::clone(book.as_ref()));
            }
            let built = Arc::new(Self::build_bundled(true)?);
            let _ = NORMALIZED_BOOK.set(Arc::clone(&built));
            return Ok(NORMALIZED_BOOK
                .get()
                .map(|book| Self::clone(book.as_ref()))
                .unwrap_or_else(|| Self::clone(built.as_ref())));
        }
        Self::build_bundled_with_budget(true, cache_budget)
    }

    pub fn normalized_with_dir(directory: &Path) -> Result<Self, DocsightError> {
        Self::normalized_with_dir_and_limits(directory, FontCacheBudget::effective()?)
    }

    pub fn normalized_with_dir_and_budget(
        directory: &Path,
        budget: &ResourceBudget,
    ) -> Result<Self, DocsightError> {
        budget.validate()?;
        Self::normalized_with_dir_and_limits(directory, FontCacheBudget::from_budget(budget))
    }

    fn normalized_with_dir_and_limits(
        directory: &Path,
        budget: FontCacheBudget,
    ) -> Result<Self, DocsightError> {
        let mut book = Self::build_bundled_with_budget(true, budget)?;
        book.read_directory_with_budget(directory, budget)?;
        Ok(book)
    }

    pub fn shares_storage(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn cached_bytes(&self) -> usize {
        self.inner.cached_bytes()
    }

    pub fn trim_caches_to_fraction(&self, retain_fraction: f64) -> usize {
        self.inner.trim_caches_to_fraction(retain_fraction)
    }

    pub fn register_with_coordinator(&self, coordinator: &MemoryCoordinator) {
        let participant: Arc<dyn EvictionParticipant> =
            Arc::clone(&self.inner) as Arc<dyn EvictionParticipant>;
        coordinator.register(Arc::downgrade(&participant));
    }

    pub fn has_external_fonts(&self) -> bool {
        !self.inner.external_files.is_empty()
    }

    pub fn loaded_external_face_bytes(&self) -> usize {
        self.inner.external_cache.resident_bytes()
    }

    pub fn read_directory(&mut self, directory: &Path) -> Result<(), DocsightError> {
        self.read_directory_with_budget(directory, FontCacheBudget::effective()?)
    }

    pub fn read_directory_with_limit(
        &mut self,
        directory: &Path,
        max_font_bytes: u64,
    ) -> Result<(), DocsightError> {
        let mut budget = FontCacheBudget::effective()?;
        budget.max_font_bytes = Some(max_font_bytes);
        self.read_directory_with_budget(directory, budget)
    }

    fn read_directory_with_budget(
        &mut self,
        directory: &Path,
        budget: FontCacheBudget,
    ) -> Result<(), DocsightError> {
        let max_font_bytes = budget.max_font_bytes;
        let max_font_files = budget.max_font_files;
        let entries = std::fs::read_dir(directory).map_err(|source| DocsightError::Io {
            path: directory.to_path_buf(),
            source,
        })?;
        let mut paths = Vec::new();
        for entry in entries {
            let path = entry
                .map_err(|source| DocsightError::Io {
                    path: directory.to_path_buf(),
                    source,
                })?
                .path();
            if path.extension().is_some_and(|extension| {
                extension.eq_ignore_ascii_case("ttf") || extension.eq_ignore_ascii_case("otf")
            }) {
                paths.push(path);
                if let Some(limit) = max_font_files
                    && paths.len() > limit
                {
                    return Err(DocsightError::ResourceLimit {
                        resource: "font files".to_owned(),
                        limit: limit as u64,
                    });
                }
            }
        }
        paths.sort();
        let inner = Arc::make_mut(&mut self.inner);
        let cache = inner.external_cache.clone();
        for path in paths {
            let metadata =
                std::fs::symlink_metadata(&path).map_err(|source| DocsightError::Io {
                    path: path.clone(),
                    source,
                })?;
            if !metadata.is_file() {
                return Err(font_error(
                    "font path must be a regular file without symlinks",
                ));
            }
            if let Some(limit) = max_font_bytes
                && metadata.len() > limit
            {
                return Err(DocsightError::ResourceLimit {
                    resource: "font bytes".to_owned(),
                    limit,
                });
            }
            let file_name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .ok_or_else(|| font_error("font path has no file name"))?;
            let source: Arc<dyn ByteSource> = Arc::new(FileByteSource::open(&path).map_err(
                |source| DocsightError::Io {
                    path: path.clone(),
                    source,
                },
            )?);
            let face = FontFace::from_lazy_source(source, cache.clone(), budget)?;
            insert_face(inner, face, Some(file_name))?;
        }
        inner.fingerprint = OnceLock::new();
        Ok(())
    }

    pub fn has_exact_family(&self, family: &str, bold: bool, italic: bool) -> bool {
        let key = (family.to_lowercase(), bold, italic);
        self.inner.external_faces.contains_key(&key)
            || (self.inner.has_bundled && bundled_descriptor_index(&key.0, bold, italic).is_some())
    }

    pub fn resolve(
        &self,
        family: &str,
        bold: bool,
        italic: bool,
    ) -> Result<FontFace, DocsightError> {
        let exact_key = (family.to_lowercase(), bold, italic);
        let selected_key =
            if !self.inner.normalized || self.inner.external_keys.contains(&exact_key) {
                exact_key
            } else {
                (normalized_family(family).to_lowercase(), bold, italic)
            };
        let mut face = if let Some(face) = self.inner.external_faces.get(&selected_key) {
            face.clone()
        } else if self.inner.has_bundled
            && let Some(index) =
                bundled_descriptor_index(&selected_key.0, selected_key.1, selected_key.2)
        {
            self.inner.resolve_bundled(index)?
        } else {
            return Err(DocsightError::FontUnavailable {
                font: docsight_core::FontRequirement {
                    family: family.to_owned(),
                    bold,
                    italic,
                },
                location: None,
            });
        };
        if self.inner.normalized && family.eq_ignore_ascii_case("Symbol") {
            face.unicode_symbol_encoding = true;
        }
        Ok(face)
    }

    pub fn fingerprint(&self) -> String {
        if let Some(cached) = self.inner.fingerprint.get() {
            return cached.clone();
        }
        let mut ordered: BTreeMap<(&str, bool, bool), &str> = BTreeMap::new();
        if self.inner.has_bundled {
            for (descriptor, sha256_hex) in
                BUNDLED_DESCRIPTORS.iter().zip(BUNDLED_SHA256_HEX.iter())
            {
                ordered.insert(
                    (descriptor.family_lower, descriptor.bold, descriptor.italic),
                    *sha256_hex,
                );
            }
        }
        for (key, face) in &self.inner.external_faces {
            ordered.insert((key.0.as_str(), key.1, key.2), face.sha256.as_str());
        }
        let mut digest = Sha256::new();
        digest.update(b"docsight-fonts/rustybuzz-0.20.1/outline-v1");
        if self.inner.normalized {
            digest.update(NORMALIZED_PROFILE.as_bytes());
        }
        for ((family_lower, bold, italic), sha256) in ordered {
            digest.update(family_lower.as_bytes());
            digest.update([u8::from(bold), u8::from(italic)]);
            digest.update(sha256.as_bytes());
        }
        if !self.inner.external_files.is_empty() {
            digest.update(b"docsight-fonts/external-dir/v1");
            for (name, sha256) in &self.inner.external_files {
                digest.update(name.as_bytes());
                digest.update([0_u8]);
                digest.update(sha256.as_bytes());
            }
        }
        let computed = format_sha256_hex(&digest.finalize().into());
        let _ = self.inner.fingerprint.set(computed.clone());
        self.inner.fingerprint.get().cloned().unwrap_or(computed)
    }

    pub fn inventory_faces(&self) -> Result<Vec<FontFaceInfo>, DocsightError> {
        let bundled_count = if self.inner.has_bundled {
            BUNDLED_DESCRIPTORS.len()
        } else {
            0
        };
        let mut faces = Vec::with_capacity(bundled_count + self.inner.external_faces.len());
        if self.inner.has_bundled {
            for (index, descriptor) in BUNDLED_DESCRIPTORS.iter().enumerate() {
                let face = self.inner.resolve_bundled(index)?;
                let key = (
                    descriptor.family_lower.to_owned(),
                    descriptor.bold,
                    descriptor.italic,
                );
                let source = if self.inner.external_keys.contains(&key) {
                    FontSourceKind::FontDir
                } else {
                    FontSourceKind::Bundled
                };
                let data = face.acquire_data()?;
                let ranges = data.covered_ranges()?;
                faces.push(FontFaceInfo {
                    family: face.family.clone(),
                    style: font_style_name(face.bold, face.italic),
                    bold: face.bold,
                    italic: face.italic,
                    source,
                    sha256: face.sha256.clone(),
                    script_tags: script_tags_from_ranges(ranges),
                    covered_range_count: ranges.len(),
                    covered_codepoint_count: count_covered_codepoints(ranges),
                });
            }
        }
        for (key, face) in &self.inner.external_faces {
            let source = if self.inner.external_keys.contains(key) {
                FontSourceKind::FontDir
            } else {
                FontSourceKind::Bundled
            };
            let data = face.acquire_data()?;
            let ranges = data.covered_ranges()?;
            faces.push(FontFaceInfo {
                family: face.family.clone(),
                style: font_style_name(face.bold, face.italic),
                bold: face.bold,
                italic: face.italic,
                source,
                sha256: face.sha256.clone(),
                script_tags: script_tags_from_ranges(ranges),
                covered_range_count: ranges.len(),
                covered_codepoint_count: count_covered_codepoints(ranges),
            });
        }
        faces.sort_by(|left, right| {
            (
                left.family.to_lowercase(),
                left.bold,
                left.italic,
                &left.sha256,
            )
                .cmp(&(
                    right.family.to_lowercase(),
                    right.bold,
                    right.italic,
                    &right.sha256,
                ))
        });
        Ok(faces)
    }

    pub fn resolve_with_status(
        &self,
        family: &str,
        bold: bool,
        italic: bool,
        alt_name: Option<&str>,
    ) -> FontResolutionEntry {
        let exact_key = (family.to_lowercase(), bold, italic);
        let alt_key = alt_name
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| (value.to_lowercase(), bold, italic));
        let (selected_key, used_alt) =
            if !self.inner.normalized || self.inner.external_keys.contains(&exact_key) {
                (exact_key.clone(), false)
            } else if let Some(ref alt) = alt_key
                && self.inner.external_keys.contains(alt)
            {
                (alt.clone(), true)
            } else {
                (
                    (normalized_family(family).to_lowercase(), bold, italic),
                    false,
                )
            };
        let resolved_meta = if let Some(face) = self.inner.external_faces.get(&selected_key) {
            Some((face.family.as_str(), face.sha256.as_str()))
        } else if self.inner.has_bundled
            && let Some(index) =
                bundled_descriptor_index(&selected_key.0, selected_key.1, selected_key.2)
        {
            Some((BUNDLED_DESCRIPTORS[index].family, BUNDLED_SHA256_HEX[index]))
        } else {
            None
        };
        match resolved_meta {
            Some((resolved_family, resolved_sha256)) => {
                let exact_match = !used_alt
                    && resolved_family.eq_ignore_ascii_case(family)
                    && !(self.inner.normalized && family.eq_ignore_ascii_case("Symbol"));
                let (status, reason) = if exact_match {
                    (FontResolutionStatus::Exact, None)
                } else if used_alt {
                    (
                        FontResolutionStatus::Substitute,
                        Some(format!(
                            "font table altName resolved '{}' to '{}'",
                            family, resolved_family
                        )),
                    )
                } else if self.inner.normalized && family.eq_ignore_ascii_case("Symbol") {
                    (
                        FontResolutionStatus::Substitute,
                        Some(format!(
                            "Symbol encoding mapped to '{}' under {}",
                            resolved_family, NORMALIZED_PROFILE
                        )),
                    )
                } else {
                    (
                        FontResolutionStatus::Substitute,
                        Some(format!(
                            "{} maps '{}' to '{}'",
                            NORMALIZED_PROFILE, family, resolved_family
                        )),
                    )
                };
                FontResolutionEntry {
                    requested: family.to_owned(),
                    bold,
                    italic,
                    resolved: Some(resolved_family.to_owned()),
                    resolved_sha256: Some(resolved_sha256.to_owned()),
                    status,
                    reason,
                }
            }
            None => FontResolutionEntry {
                requested: family.to_owned(),
                bold,
                italic,
                resolved: None,
                resolved_sha256: None,
                status: FontResolutionStatus::Unavailable,
                reason: Some("no matching face in bundled or configured font directory".to_owned()),
            },
        }
    }

    pub fn font_doctor_report(
        &self,
        requests: &[FontResolutionRequest],
    ) -> Result<FontInventoryReport, DocsightError> {
        let faces = self.inventory_faces()?;
        let mut deduped: BTreeMap<(String, bool, bool), FontResolutionRequest> = BTreeMap::new();
        for request in requests {
            let trimmed = request.family.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = (trimmed.to_lowercase(), request.bold, request.italic);
            deduped.entry(key).or_insert_with(|| FontResolutionRequest {
                family: trimmed.to_owned(),
                bold: request.bold,
                italic: request.italic,
                alt_name: request.alt_name.clone(),
            });
        }
        let resolutions = deduped
            .into_values()
            .map(|request| {
                self.resolve_with_status(
                    &request.family,
                    request.bold,
                    request.italic,
                    request.alt_name.as_deref(),
                )
            })
            .collect();
        Ok(FontInventoryReport {
            profile: if self.inner.normalized {
                NORMALIZED_PROFILE
            } else {
                "bundled-strict-v1"
            },
            fingerprint: self.fingerprint(),
            external_dir_configured: configured_font_dir().is_some(),
            external_file_count: self.inner.external_files.len(),
            faces,
            resolutions,
        })
    }

    pub fn face_metrics(
        &self,
        family: &str,
        bold: bool,
        italic: bool,
    ) -> Result<(f32, f32, f32), DocsightError> {
        let face = self.resolve(family, bold, italic)?;
        Ok((
            face.inner.ascent / face.inner.units_per_em,
            face.inner.descent / face.inner.units_per_em,
            face.inner.line_gap / face.inner.units_per_em,
        ))
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum FontSourceKind {
    Bundled,
    FontDir,
}

impl FontSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bundled => "bundled",
            Self::FontDir => "font_dir",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum FontResolutionStatus {
    Exact,
    Substitute,
    Unavailable,
}

impl FontResolutionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Substitute => "substitute",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FontFaceInfo {
    pub family: String,
    pub style: &'static str,
    pub bold: bool,
    pub italic: bool,
    pub source: FontSourceKind,
    pub sha256: String,
    pub script_tags: Vec<&'static str>,
    pub covered_range_count: usize,
    pub covered_codepoint_count: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FontResolutionRequest {
    pub family: String,
    pub bold: bool,
    pub italic: bool,
    pub alt_name: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FontResolutionEntry {
    pub requested: String,
    pub bold: bool,
    pub italic: bool,
    pub resolved: Option<String>,
    pub resolved_sha256: Option<String>,
    pub status: FontResolutionStatus,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FontInventoryReport {
    pub profile: &'static str,
    pub fingerprint: String,
    pub external_dir_configured: bool,
    pub external_file_count: usize,
    pub faces: Vec<FontFaceInfo>,
    pub resolutions: Vec<FontResolutionEntry>,
}

pub const DEFAULT_INSPECTED_FONTS: &[&str] = &[
    "Arial",
    "Calibri",
    "Cambria",
    "Consolas",
    "Courier New",
    "DejaVu Sans",
    "Georgia",
    "Liberation Mono",
    "Liberation Sans",
    "Liberation Serif",
    "Symbol",
    "Times New Roman",
];

fn font_style_name(bold: bool, italic: bool) -> &'static str {
    match (bold, italic) {
        (false, false) => "regular",
        (true, false) => "bold",
        (false, true) => "italic",
        (true, true) => "bold_italic",
    }
}

fn script_tags_from_ranges(ranges: &[(u32, u32)]) -> Vec<&'static str> {
    const SCRIPTS: &[(&str, u32, u32)] = &[
        ("Latn", 0x0041, 0x024F),
        ("Grek", 0x0370, 0x03FF),
        ("Cyrl", 0x0400, 0x052F),
        ("Hebr", 0x0590, 0x05FF),
        ("Arab", 0x0600, 0x06FF),
        ("Deva", 0x0900, 0x097F),
        ("Hang", 0xAC00, 0xD7AF),
        ("Hira", 0x3040, 0x309F),
        ("Kana", 0x30A0, 0x30FF),
        ("Hani", 0x4E00, 0x9FFF),
    ];
    let mut tags = Vec::new();
    for &(tag, start, end) in SCRIPTS {
        if ranges
            .iter()
            .any(|&(range_start, range_end)| range_start <= end && range_end >= start)
        {
            tags.push(tag);
        }
    }
    tags
}

fn count_covered_codepoints(ranges: &[(u32, u32)]) -> u64 {
    ranges.iter().fold(0_u64, |acc, &(start, end)| {
        acc.saturating_add(u64::from(end.saturating_sub(start)).saturating_add(1))
    })
}

fn insert_face(
    inner: &mut FontBookInner,
    face: FontFace,
    external_name: Option<String>,
) -> Result<(), DocsightError> {
    let key = (face.family.to_lowercase(), face.bold, face.italic);
    let sha256 = face.sha256.clone();
    if inner.has_bundled
        && let Some(index) = bundled_descriptor_index(&key.0, key.1, key.2)
    {
        if BUNDLED_SHA256_HEX[index] != sha256 {
            return Err(font_error(format!(
                "font {} has ambiguous files for the same weight and slant",
                face.family
            )));
        }
    } else if let Some(previous) = inner.external_faces.get(&key) {
        if previous.sha256 != sha256 {
            return Err(font_error(format!(
                "font {} has ambiguous files for the same weight and slant",
                face.family
            )));
        }
    } else {
        inner.external_faces.insert(key.clone(), face);
    }
    if let Some(file_name) = external_name {
        inner.external_files.insert(file_name, sha256);
        inner.external_keys.insert(key);
    }
    Ok(())
}

pub fn normalized_family(family: &str) -> &'static str {
    match family.to_ascii_lowercase().as_str() {
        "liberation mono" | "courier" | "courier new" | "consolas" | "cascadia code"
        | "cascadia mono" | "menlo" | "monaco" | "dejavu sans mono" | "noto sans mono" => {
            "Liberation Mono"
        }
        "liberation serif" | "times" | "times new roman" | "georgia" | "cambria" | "palatino"
        | "palatino linotype" | "book antiqua" | "dejavu serif" | "noto serif" => {
            "Liberation Serif"
        }
        _ => NORMALIZED_SANS,
    }
}

const BUNDLED: &[&[u8]] = &[
    include_bytes!("../assets/DejaVuSans.ttf"),
    include_bytes!("../assets/DejaVuSans-Bold.ttf"),
    include_bytes!("../assets/DejaVuSans-Oblique.ttf"),
    include_bytes!("../assets/DejaVuSans-BoldOblique.ttf"),
    include_bytes!("../assets/LiberationSans-Regular.ttf"),
    include_bytes!("../assets/LiberationSans-Bold.ttf"),
    include_bytes!("../assets/LiberationSans-Italic.ttf"),
    include_bytes!("../assets/LiberationSans-BoldItalic.ttf"),
    include_bytes!("../assets/LiberationSerif-Regular.ttf"),
    include_bytes!("../assets/LiberationSerif-Bold.ttf"),
    include_bytes!("../assets/LiberationSerif-Italic.ttf"),
    include_bytes!("../assets/LiberationSerif-BoldItalic.ttf"),
    include_bytes!("../assets/LiberationMono-Regular.ttf"),
    include_bytes!("../assets/LiberationMono-Bold.ttf"),
    include_bytes!("../assets/LiberationMono-Italic.ttf"),
    include_bytes!("../assets/LiberationMono-BoldItalic.ttf"),
];

const SYMBOL_ENCODING: [u32; 256] = [
    0x0000, 0x0001, 0x0002, 0x0003, 0x0004, 0x0005, 0x0006, 0x0007, 0x0008, 0x0009, 0x000a, 0x000b,
    0x000c, 0x000d, 0x000e, 0x000f, 0x0010, 0x0011, 0x0012, 0x0013, 0x0014, 0x0015, 0x0016, 0x0017,
    0x0018, 0x0019, 0x001a, 0x001b, 0x001c, 0x001d, 0x001e, 0x001f, 0x0020, 0x0021, 0x2200, 0x0023,
    0x2203, 0x0025, 0x0026, 0x220d, 0x0028, 0x0029, 0x2217, 0x002b, 0x002c, 0x2212, 0x002e, 0x002f,
    0x0030, 0x0031, 0x0032, 0x0033, 0x0034, 0x0035, 0x0036, 0x0037, 0x0038, 0x0039, 0x003a, 0x003b,
    0x003c, 0x003d, 0x003e, 0x003f, 0x2245, 0x0391, 0x0392, 0x03a7, 0x0394, 0x0395, 0x03a6, 0x0393,
    0x0397, 0x0399, 0x03d1, 0x039a, 0x039b, 0x039c, 0x039d, 0x039f, 0x03a0, 0x0398, 0x03a1, 0x03a3,
    0x03a4, 0x03a5, 0x03c2, 0x03a9, 0x039e, 0x03a8, 0x0396, 0x005b, 0x2234, 0x005d, 0x22a5, 0x005f,
    0xf8e5, 0x03b1, 0x03b2, 0x03c7, 0x03b4, 0x03b5, 0x03c6, 0x03b3, 0x03b7, 0x03b9, 0x03d5, 0x03ba,
    0x03bb, 0x03bc, 0x03bd, 0x03bf, 0x03c0, 0x03b8, 0x03c1, 0x03c3, 0x03c4, 0x03c5, 0x03d6, 0x03c9,
    0x03be, 0x03c8, 0x03b6, 0x007b, 0x007c, 0x007d, 0x223c, 0x007f, 0x0080, 0x0081, 0x0082, 0x0083,
    0x0084, 0x0085, 0x0086, 0x0087, 0x0088, 0x0089, 0x008a, 0x008b, 0x008c, 0x008d, 0x008e, 0x008f,
    0x0090, 0x0091, 0x0092, 0x0093, 0x0094, 0x0095, 0x0096, 0x0097, 0x0098, 0x0099, 0x009a, 0x009b,
    0x009c, 0x009d, 0x009e, 0x009f, 0x0000, 0x03d2, 0x2032, 0x2264, 0x2044, 0x221e, 0x0192, 0x2663,
    0x2666, 0x2665, 0x2660, 0x2194, 0x2190, 0x2191, 0x2192, 0x2193, 0x00b0, 0x00b1, 0x2033, 0x2265,
    0x00d7, 0x221d, 0x2202, 0x2022, 0x00f7, 0x2260, 0x2261, 0x2248, 0x2026, 0xf8e6, 0xf8e7, 0x21b5,
    0x2135, 0x2111, 0x211c, 0x2118, 0x2297, 0x2295, 0x2205, 0x2229, 0x222a, 0x2283, 0x2287, 0x2284,
    0x2282, 0x2286, 0x2208, 0x2209, 0x2220, 0x2207, 0x00ae, 0x00a9, 0x2122, 0x220f, 0x221a, 0x22c5,
    0x00ac, 0x2227, 0x2228, 0x21d4, 0x21d0, 0x21d1, 0x21d2, 0x21d3, 0x22c4, 0x2329, 0xf8e8, 0xf8e9,
    0xf8ea, 0x2211, 0xf8eb, 0xf8ec, 0xf8ed, 0xf8ee, 0xf8ef, 0xf8f0, 0xf8f1, 0xf8f2, 0xf8f3, 0xf8f4,
    0xf8ff, 0x232a, 0x222b, 0x2320, 0xf8f5, 0x2321, 0xf8f6, 0xf8f7, 0xf8f8, 0xf8f9, 0xf8fa, 0xf8fb,
    0xf8fc, 0xf8fd, 0xf8fe, 0x0000,
];

fn decode_symbol_character(character: char) -> Result<char, DocsightError> {
    let index = u32::from(character)
        .checked_sub(0xf000)
        .filter(|index| *index < 256)
        .ok_or_else(|| font_error("Symbol character is outside its private encoding"))?;
    let value = SYMBOL_ENCODING[index as usize];
    char::from_u32(value)
        .filter(|value| !value.is_control())
        .ok_or_else(|| DocsightError::UnsupportedFeature {
            feature: format!(
                "unassigned Symbol encoding character U+{:04X}",
                u32::from(character)
            ),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_book() -> FontBook {
        FontBook {
            inner: Arc::new(FontBookInner {
                bundled_slots: Box::new([]),
                bundled_budget: FontCacheBudget::bundled_default(),
                has_bundled: false,
                external_faces: BTreeMap::new(),
                normalized: false,
                external_files: BTreeMap::new(),
                external_keys: BTreeSet::new(),
                external_cache: SlruCache::new(docsight_core::DEFAULT_FONT_CACHE_BYTES),
                fingerprint: OnceLock::new(),
            }),
        }
    }

    fn build_synthetic_named_ttf(records: &[(u16, u16, u16, u16, &str)]) -> Vec<u8> {
        let mut head = vec![0_u8; 54];
        head[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        head[12..16].copy_from_slice(&0x5f0f_3cf5_u32.to_be_bytes());
        head[18..20].copy_from_slice(&1000_u16.to_be_bytes());
        let mut hhea = vec![0_u8; 36];
        hhea[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        hhea[4..6].copy_from_slice(&800_i16.to_be_bytes());
        hhea[6..8].copy_from_slice(&(-200_i16).to_be_bytes());
        hhea[34..36].copy_from_slice(&1_u16.to_be_bytes());
        let maxp = vec![0x00, 0x01, 0x00, 0x00, 0x00, 0x01];
        let hmtx = vec![0x01, 0xf4, 0x00, 0x00];
        let mut name_storage = Vec::new();
        let mut name_records = Vec::new();
        for &(platform_id, encoding_id, language_id, name_id, value) in records {
            let encoded = if platform_id == 1 {
                value.as_bytes().to_vec()
            } else {
                value
                    .encode_utf16()
                    .flat_map(u16::to_be_bytes)
                    .collect::<Vec<_>>()
            };
            let offset = u16::try_from(name_storage.len()).unwrap_or(0);
            let length = u16::try_from(encoded.len()).unwrap_or(0);
            name_storage.extend_from_slice(&encoded);
            name_records.extend_from_slice(&platform_id.to_be_bytes());
            name_records.extend_from_slice(&encoding_id.to_be_bytes());
            name_records.extend_from_slice(&language_id.to_be_bytes());
            name_records.extend_from_slice(&name_id.to_be_bytes());
            name_records.extend_from_slice(&length.to_be_bytes());
            name_records.extend_from_slice(&offset.to_be_bytes());
        }
        let mut name_table = Vec::new();
        let count = u16::try_from(records.len()).unwrap_or(0);
        let string_offset = 6_u16.saturating_add(count.saturating_mul(12));
        name_table.extend_from_slice(&0_u16.to_be_bytes());
        name_table.extend_from_slice(&count.to_be_bytes());
        name_table.extend_from_slice(&string_offset.to_be_bytes());
        name_table.extend_from_slice(&name_records);
        name_table.extend_from_slice(&name_storage);

        let tables: [([u8; 4], Vec<u8>); 5] = [
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"maxp", maxp),
            (*b"name", name_table),
        ];
        let count_u16 = tables.len() as u16;
        let mut output = Vec::new();
        output.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        output.extend_from_slice(&count_u16.to_be_bytes());
        output.extend_from_slice(&64_u16.to_be_bytes());
        output.extend_from_slice(&2_u16.to_be_bytes());
        output.extend_from_slice(&16_u16.to_be_bytes());
        let mut offset = 12_u32 + u32::from(count_u16) * 16;
        for (tag, data) in &tables {
            output.extend_from_slice(tag);
            output.extend_from_slice(&0_u32.to_be_bytes());
            output.extend_from_slice(&offset.to_be_bytes());
            output.extend_from_slice(&(data.len() as u32).to_be_bytes());
            offset += data.len() as u32;
            while !offset.is_multiple_of(4) {
                offset += 1;
            }
        }
        for (_, data) in &tables {
            output.extend_from_slice(data);
            while !output.len().is_multiple_of(4) {
                output.push(0);
            }
        }
        output
    }

    #[test]
    fn bundled_books_share_one_cached_instance_and_precomputed_digests_match()
    -> Result<(), DocsightError> {
        let first = FontBook::bundled_shared()?;
        let second = FontBook::bundled_shared()?;
        assert!(Arc::ptr_eq(&first, &second));
        let norm_first = FontBook::normalized_shared()?;
        let norm_second = FontBook::normalized_shared()?;
        assert!(Arc::ptr_eq(&norm_first, &norm_second));
        assert!(FontBook::bundled()?.shares_storage(&FontBook::bundled()?));
        assert!(FontBook::normalized()?.shares_storage(&FontBook::normalized()?));
        for (index, (&bytes, precomputed)) in BUNDLED.iter().zip(BUNDLED_SHA256).enumerate() {
            let fresh: [u8; 32] = Sha256::digest(bytes).into();
            assert_eq!(precomputed, fresh);
            let face = FontFace::parse_static_with_digest_and_budget(
                bytes,
                precomputed,
                FontCacheBudget::bundled_default(),
            )?;
            assert!(face.is_static());
            assert_eq!(face.sha256, format_sha256_hex(&fresh));
            assert_eq!(face.sha256, BUNDLED_SHA256_HEX[index]);
            let desc = &BUNDLED_DESCRIPTORS[index];
            assert_eq!(face.family, desc.family);
            assert_eq!(face.family.to_lowercase(), desc.family_lower);
            assert_eq!(face.bold, desc.bold);
            assert_eq!(face.italic, desc.italic);
        }
        let fresh_book = FontBook::build_bundled(true)?;
        assert_eq!(fresh_book.materialized_bundled_face_count(), 0);
        let _ = fresh_book.fingerprint();
        let status = fresh_book.resolve_with_status("Calibri", false, false, None);
        assert_eq!(status.resolved.as_deref(), Some(NORMALIZED_SANS));
        assert_eq!(fresh_book.materialized_bundled_face_count(), 0);
        let resolved = fresh_book.resolve("Calibri", false, false)?;
        assert_eq!(resolved.family, NORMALIZED_SANS);
        assert_eq!(fresh_book.materialized_bundled_face_count(), 1);
        Ok(())
    }

    #[test]
    fn family_name_prefers_typographic_and_canonical_platform_over_first_entry()
    -> Result<(), DocsightError> {
        let bytes = build_synthetic_named_ttf(&[
            (1, 0, 0, 1, "Legacy First"),
            (3, 1, 0x0407, 16, "Deutsch Family"),
            (0, 3, 0, 16, "Unicode Family"),
            (3, 1, 0x0409, 16, "Canonical Family"),
            (3, 1, 0x0409, 1, "Legacy Win"),
        ]);
        let face = FontFace::parse(Arc::from(bytes))?;
        assert_eq!(face.family, "Canonical Family");

        let unicode_only = build_synthetic_named_ttf(&[
            (3, 1, 0x0409, 1, "Legacy Win"),
            (0, 3, 0, 16, "Unicode Typographic"),
        ]);
        assert_eq!(
            FontFace::parse(Arc::from(unicode_only))?.family,
            "Unicode Typographic"
        );
        Ok(())
    }

    #[test]
    fn shaping_and_bitmap_caches_are_deterministic_and_share_rasterizer()
    -> Result<(), DocsightError> {
        let face = FontBook::bundled()?.resolve(DEFAULT_FAMILY, false, false)?;
        let session = face.shaping_session()?;
        let first = session.shape_cached("office Café", 12.0)?;
        let second = face.shape_cached("office Café", 12.0)?;
        assert!(Arc::ptr_eq(&first.glyphs, &second.glyphs));
        assert_eq!(first, second);
        let empty = face.shape_cached("", 12.0)?;
        assert!(empty.glyphs.is_empty());
        assert_eq!(empty.ascent, face.ascent(12.0)?);
        let (offset, thickness) = face.underline_metrics(12.0)?;
        assert!(thickness > 0.0 && offset.is_finite());
        assert!(face.has_glyph('é')?);
        assert!(!face.has_glyph('\u{10ffff}')?);
        assert_eq!(face.glyph_coverage("Café\u{10ffff}")?, (4, 5));

        let raster_a = face.rasterizer()?;
        let raster_b = face.rasterizer()?;
        let face_clone = face.clone();
        assert!(face.shares_rasterizer(&face_clone));
        let glyph_id = first.glyphs[0].id;
        let bmp_a = raster_a.rasterize_cached(glyph_id, 24.0)?;
        let bmp_b = raster_b.rasterize_cached(glyph_id, 24.0)?;
        assert!(Arc::ptr_eq(&bmp_a, &bmp_b));
        assert_eq!(bmp_a.coverage, bmp_b.coverage);
        Ok(())
    }

    #[test]
    fn concurrent_shaping_and_bitmap_cache_inserts_share_canonical_arc() -> Result<(), DocsightError>
    {
        let book = FontBook::build_bundled(false)?;
        let face = book.resolve(DEFAULT_FAMILY, false, false)?;
        let thread_count = 4;
        let shape_barrier = std::sync::Barrier::new(thread_count);
        let shaped_results = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(thread_count);
            for index in 0..thread_count {
                let face_ref = &face;
                let barrier_ref = &shape_barrier;
                handles.push(
                    scope.spawn(move || -> Result<CachedShapedText, DocsightError> {
                        let session = face_ref.shaping_session()?;
                        barrier_ref.wait();
                        if index % 2 == 0 {
                            session.shape_cached("concurrent Café", 12.0)
                        } else {
                            face_ref.shape_cached("concurrent Café", 12.0)
                        }
                    }),
                );
            }
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .map_err(|_| font_error("shaping worker thread panicked"))?
                })
                .collect::<Result<Vec<_>, _>>()
        })?;
        let canonical_shaped = &shaped_results[0];
        for entry in &shaped_results[1..] {
            assert!(Arc::ptr_eq(&canonical_shaped.glyphs, &entry.glyphs));
            assert_eq!(canonical_shaped, entry);
        }
        let after_shaped = face.shape_cached("concurrent Café", 12.0)?;
        assert!(Arc::ptr_eq(&canonical_shaped.glyphs, &after_shaped.glyphs));

        let glyph_id = canonical_shaped.glyphs[0].id;
        let raster_barrier = std::sync::Barrier::new(thread_count);
        let bitmap_results = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(thread_count);
            for _ in 0..thread_count {
                let face_ref = &face;
                let barrier_ref = &raster_barrier;
                handles.push(scope.spawn(
                    move || -> Result<Arc<CachedGlyphBitmap>, DocsightError> {
                        let rasterizer = face_ref.rasterizer()?;
                        barrier_ref.wait();
                        rasterizer.rasterize_cached(glyph_id, 24.0)
                    },
                ));
            }
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .map_err(|_| font_error("rasterizer worker thread panicked"))?
                })
                .collect::<Result<Vec<_>, _>>()
        })?;
        let canonical_bitmap = &bitmap_results[0];
        for entry in &bitmap_results[1..] {
            assert!(Arc::ptr_eq(canonical_bitmap, entry));
            assert_eq!(canonical_bitmap.coverage, entry.coverage);
        }
        let after_bitmap = face.rasterize_cached(glyph_id, 24.0)?;
        assert!(Arc::ptr_eq(canonical_bitmap, &after_bitmap));
        Ok(())
    }

    #[test]
    fn byte_lru_evicts_oldest_entries_deterministically() {
        let mut cache = ByteLru::new(10);
        cache.insert("a", 1_u8, 4);
        cache.insert("b", 2_u8, 4);
        assert_eq!(cache.get(&"a").copied(), Some(1));
        cache.insert("c", 3_u8, 4);
        assert_eq!(cache.get(&"b"), None);
        assert_eq!(cache.get(&"a").copied(), Some(1));
        assert_eq!(cache.get(&"c").copied(), Some(3));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.current_bytes(), 8);
        assert!(!cache.insert("oversized", 4_u8, 20));
        assert_eq!(cache.get(&"oversized"), None);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn external_font_dir_changes_fingerprint_and_loads_lazily()
    -> Result<(), Box<dyn std::error::Error>> {
        let missing = tempfile::tempdir()?.path().join("missing-fonts");
        assert!(FontBook::normalized_with_dir(&missing).is_err());

        let directory = tempfile::tempdir()?;
        let extra = build_synthetic_named_ttf(&[(3, 1, 0x0409, 16, "Extra Synthetic")]);
        std::fs::write(directory.path().join("extra.ttf"), extra)?;
        std::fs::write(directory.path().join("bundled_copy.ttf"), BUNDLED[0])?;
        let unused_bytes = BUNDLED[4];
        std::fs::write(directory.path().join("unused_liberation.ttf"), unused_bytes)?;
        let default_book = FontBook::build_bundled(true)?;
        let custom_book = FontBook::normalized_with_dir(directory.path())?;
        assert!(custom_book.has_external_fonts());
        assert_eq!(custom_book.loaded_external_face_bytes(), 0);
        assert_ne!(custom_book.fingerprint(), default_book.fingerprint());
        assert_eq!(
            custom_book.fingerprint(),
            FontBook::normalized_with_dir(directory.path())?.fingerprint()
        );
        let extra_face = custom_book.resolve("Extra Synthetic", false, false)?;
        assert_eq!(extra_face.family, "Extra Synthetic");
        assert!(!extra_face.is_static());
        assert!(!extra_face.is_loaded());
        assert_eq!(custom_book.loaded_external_face_bytes(), 0);
        assert_eq!(extra_face.ascent(12.0)?, 9.6);
        assert!(!extra_face.is_loaded());

        let used_dir = tempfile::tempdir()?;
        let mut renamed_a = BUNDLED[0].to_vec();
        let renamed_b = BUNDLED[4].to_vec();
        std::fs::write(used_dir.path().join("face_a.ttf"), &renamed_a)?;
        std::fs::write(used_dir.path().join("face_b.ttf"), &renamed_b)?;
        renamed_a.clear();
        let mut lazy_book = empty_book();
        lazy_book.read_directory(used_dir.path())?;
        assert_eq!(lazy_book.loaded_external_face_bytes(), 0);
        let face_a = lazy_book.resolve("DejaVu Sans", false, false)?;
        let face_b = lazy_book.resolve("Liberation Sans", false, false)?;
        assert!(!face_a.is_loaded());
        assert!(!face_b.is_loaded());
        assert!(face_a.shape("abc", 12.0)?.width > 0.0);
        assert!(face_a.is_loaded());
        assert!(!face_b.is_loaded());
        assert!(lazy_book.loaded_external_face_bytes() >= BUNDLED[0].len());
        Ok(())
    }

    #[test]
    fn font_size_and_file_count_limits_are_enforced_at_the_boundary()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("face.ttf");
        let mut bytes = BUNDLED[0].to_vec();
        bytes.resize(usize::try_from(MAX_FONT_BYTES)?, 0);
        std::fs::write(&path, &bytes)?;
        empty_book().read_directory_with_limit(directory.path(), MAX_FONT_BYTES)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_len(MAX_FONT_BYTES + 1)?;
        assert!(
            matches!(FontBook::bundled()?.read_directory_with_limit(directory.path(), MAX_FONT_BYTES), Err(DocsightError::ResourceLimit { resource, limit: MAX_FONT_BYTES }) if resource == "font bytes")
        );
        let twenty_mib = 20_u64 * 1024 * 1024;
        let large_dir = tempfile::tempdir()?;
        let large_path = large_dir.path().join("wide.ttf");
        let mut large_bytes = build_synthetic_named_ttf(&[(3, 1, 0x0409, 16, "Wide Synthetic")]);
        large_bytes.resize(usize::try_from(twenty_mib)?, 0);
        std::fs::write(&large_path, &large_bytes)?;
        let default_loaded = FontBook::normalized_with_dir(large_dir.path())?;
        assert!(default_loaded.has_external_fonts());
        assert_eq!(default_loaded.loaded_external_face_bytes(), 0);
        let expanded_budget = ResourceBudget {
            max_font_bytes: Some(24 * 1024 * 1024),
            ..ResourceBudget::default()
        };
        let loaded = FontBook::normalized_with_dir_and_budget(large_dir.path(), &expanded_budget)?;
        assert!(loaded.has_external_fonts());
        assert_eq!(loaded.loaded_external_face_bytes(), 0);
        let exact_budget = ResourceBudget {
            max_font_bytes: Some(twenty_mib),
            ..ResourceBudget::default()
        };
        assert!(FontBook::normalized_with_dir_and_budget(large_dir.path(), &exact_budget).is_ok());
        let too_tight = ResourceBudget {
            max_font_bytes: Some(twenty_mib - 1),
            ..ResourceBudget::default()
        };
        assert!(
            matches!(FontBook::normalized_with_dir_and_budget(large_dir.path(), &too_tight), Err(DocsightError::ResourceLimit { resource, limit }) if resource == "font bytes" && limit == twenty_mib - 1)
        );
        std::fs::remove_file(path)?;
        for index in 0..MAX_FONT_FILES {
            std::fs::write(directory.path().join(format!("{index:03}.ttf")), BUNDLED[0])?;
        }
        let exact_files_budget = ResourceBudget {
            max_font_files: Some(MAX_FONT_FILES),
            ..ResourceBudget::default()
        };
        FontBook::normalized_with_dir_and_budget(directory.path(), &exact_files_budget)?;
        std::fs::write(directory.path().join("extra.ttf"), BUNDLED[0])?;
        assert!(
            FontBook::bundled()?
                .read_directory(directory.path())
                .is_ok()
        );
        assert!(
            matches!(FontBook::normalized_with_dir_and_budget(directory.path(), &exact_files_budget), Err(DocsightError::ResourceLimit { resource, limit }) if resource == "font files" && limit == MAX_FONT_FILES as u64)
        );
        Ok(())
    }

    #[test]
    fn invalid_faces_sizes_and_changed_duplicate_faces_fail_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("face.ttf");
        std::fs::write(&path, b"invalid OpenType")?;
        assert!(
            FontBook::bundled()?
                .read_directory(directory.path())
                .is_err()
        );
        let mut changed = BUNDLED[0].to_vec();
        changed.push(0);
        std::fs::write(&path, &changed)?;
        assert!(
            FontBook::bundled()?
                .read_directory(directory.path())
                .is_err()
        );
        let face = FontBook::bundled()?.resolve(DEFAULT_FAMILY, false, false)?;
        for size in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert!(face.shape("text", size).is_err());
        }
        assert!(face.shape("text", 4096.0).is_ok());
        assert!(face.shape("text", 8192.0).is_ok());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn font_file_symlinks_are_not_followed() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let target = directory.path().join("font.bin");
        std::fs::write(&target, BUNDLED[0])?;
        std::os::unix::fs::symlink(&target, directory.path().join("linked.ttf"))?;
        assert!(
            FontBook::bundled()?
                .read_directory(directory.path())
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn symbol_private_encoding_is_decoded_without_changing_font_family() -> Result<(), DocsightError>
    {
        assert_eq!(decode_symbol_character('\u{f0b7}')?, '•');
        assert_eq!(decode_symbol_character('\u{f041}')?, 'Α');
        assert!(decode_symbol_character('\u{f000}').is_err());
        Ok(())
    }

    #[test]
    fn real_metrics_shaping_and_raster_share_one_face() -> Result<(), DocsightError> {
        let book = FontBook::bundled()?;
        let face = book.resolve(DEFAULT_FAMILY, false, false)?;
        assert!(face.is_static());
        let shaped = face.shape("office Café", 12.0)?;
        assert!(shaped.width > 30.0);
        assert!(face.shape("WW", 12.0)?.width > face.shape("ii", 12.0)?.width);
        let raster = face.rasterize(shaped.glyphs[0].id, 24.0)?;
        assert!(
            raster
                .coverage
                .iter()
                .any(|alpha| *alpha > 0 && *alpha < 255)
        );
        assert_eq!(book.fingerprint(), FontBook::bundled()?.fingerprint());
        let custom_budget = ResourceBudget {
            shaping_cache_bytes: Some(1234),
            glyph_cache_bytes: Some(5678),
            ..ResourceBudget::default()
        };
        let custom_norm = FontBook::normalized_with_budget(&custom_budget)?;
        let custom_face = custom_norm.resolve(DEFAULT_FAMILY, false, false)?;
        assert_eq!(
            lock_cache(&custom_face.inner.shaping_cache)?.max_bytes(),
            1234
        );
        assert_eq!(
            lock_cache(&custom_face.inner.bitmap_cache)?.max_bytes(),
            5678
        );
        Ok(())
    }

    #[test]
    fn missing_faces_and_glyphs_fail_without_substitution() -> Result<(), DocsightError> {
        let book = FontBook::bundled()?;
        assert!(book.resolve("Absent Font", false, false).is_err());
        assert!(
            book.resolve(DEFAULT_FAMILY, false, false)?
                .shape("\u{10FFFF}", 12.0)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn hostile_duplicate_and_overlapping_sfnt_tables_fail_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = build_synthetic_named_ttf(&[(3, 1, 0x0409, 16, "Amplify Test")]);
        let table_len = 64_u32;
        let table_offset = 12_u32 + 64_u32 * 16;
        let mut dup = Vec::new();
        dup.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        dup.extend_from_slice(&64_u16.to_be_bytes());
        dup.extend_from_slice(&1024_u16.to_be_bytes());
        dup.extend_from_slice(&6_u16.to_be_bytes());
        dup.extend_from_slice(&0_u16.to_be_bytes());
        for _ in 0..64 {
            dup.extend_from_slice(b"cmap");
            dup.extend_from_slice(&0_u32.to_be_bytes());
            dup.extend_from_slice(&table_offset.to_be_bytes());
            dup.extend_from_slice(&table_len.to_be_bytes());
        }
        dup.resize((table_offset + table_len) as usize, 0);
        let dup_src = docsight_core::MemByteSource::from(dup);
        assert!(read_sfnt_header_subset(&dup_src, MAX_FONT_BYTES).is_err());

        let mut overlap = Vec::new();
        overlap.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        overlap.extend_from_slice(&2_u16.to_be_bytes());
        overlap.extend_from_slice(&32_u16.to_be_bytes());
        overlap.extend_from_slice(&1_u16.to_be_bytes());
        overlap.extend_from_slice(&0_u16.to_be_bytes());
        let data_offset = 12_u32 + 2 * 16;
        overlap.extend_from_slice(b"head");
        overlap.extend_from_slice(&0_u32.to_be_bytes());
        overlap.extend_from_slice(&data_offset.to_be_bytes());
        overlap.extend_from_slice(&54_u32.to_be_bytes());
        overlap.extend_from_slice(b"cmap");
        overlap.extend_from_slice(&0_u32.to_be_bytes());
        overlap.extend_from_slice(&(data_offset + 16).to_be_bytes());
        overlap.extend_from_slice(&32_u32.to_be_bytes());
        overlap.resize((data_offset + 54) as usize, 0);
        let overlap_src = docsight_core::MemByteSource::from(overlap);
        assert!(read_sfnt_header_subset(&overlap_src, MAX_FONT_BYTES).is_err());

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mutable.ttf");
        std::fs::write(&path, &base)?;
        let mut book = empty_book();
        book.read_directory(dir.path())?;
        let face = book.resolve("Amplify Test", false, false)?;
        let mut modified = base;
        let last = modified.len() - 1;
        modified[last] ^= 0xff;
        std::fs::write(&path, modified)?;
        assert!(matches!(
            face.shape("a", 12.0),
            Err(DocsightError::VerificationFailed { .. })
        ));
        Ok(())
    }
}

#[cfg(test)]
mod normalization_tests {
    use super::*;

    #[test]
    fn normalization_is_an_upfront_policy_not_missing_font_recovery() -> Result<(), DocsightError> {
        let normalized = FontBook::build_bundled(true)?;
        let exact = FontBook::bundled()?;
        for name in [
            "Arial",
            "Aptos",
            "Calibri",
            "Uninstalled Family",
            "Liberation Sans",
        ] {
            let face = normalized.resolve(name, true, true)?;
            assert_eq!(face.family, NORMALIZED_SANS);
            assert_eq!(
                face.sha256,
                exact.resolve(NORMALIZED_SANS, true, true)?.sha256
            );
        }
        assert_eq!(
            normalized.resolve("Courier New", false, false)?.family,
            "Liberation Mono"
        );
        assert_eq!(
            normalized.resolve("Times New Roman", false, false)?.family,
            "Liberation Serif"
        );
        assert_ne!(normalized.fingerprint(), exact.fingerprint());
        assert!(matches!(
            exact.resolve("Uninstalled Family", false, false),
            Err(DocsightError::FontUnavailable { .. })
        ));
        let error = exact
            .resolve("Uninstalled Family", false, false)
            .err()
            .ok_or_else(|| font_error("exact font resolution unexpectedly succeeded"))?;
        assert!(error.to_string().contains("configured font book"));
        assert!(!error.to_string().contains("DOCSIGHT_FONT_DIR"));
        Ok(())
    }

    #[test]
    fn normalized_symbol_encoding_is_decoded_before_drawing() -> Result<(), DocsightError> {
        let face = FontBook::build_bundled(true)?.resolve("Symbol", false, false)?;
        assert_eq!(face.decoded_text("\u{f0b7}")?, "•");
        assert!(face.shape("\u{f0b7}", 11.0)?.width > 0.0);
        assert!(face.shape("\u{10ffff}", 11.0).is_err());
        Ok(())
    }

    #[test]
    fn trim_caches_to_fraction_and_coordinator_reclaim_font_cache_bytes()
    -> Result<(), DocsightError> {
        use docsight_core::{DiskSpaceSnapshot, PressureProbe, SystemMemorySnapshot};

        struct FixedProbe(SystemMemorySnapshot);
        impl PressureProbe for FixedProbe {
            fn memory_snapshot(&self) -> Option<SystemMemorySnapshot> {
                Some(self.0)
            }
            fn disk_snapshot(&self, _path: &Path) -> Option<DiskSpaceSnapshot> {
                None
            }
        }

        let book = FontBook::build_bundled(false)?;
        let face = book.resolve(DEFAULT_FAMILY, false, false)?;
        let _ = face.shape("alpha beta gamma delta", 12.0)?;
        let _ = face.rasterizer()?.rasterize_cached(1, 24.0)?;
        let before = book.cached_bytes();
        assert!(before > 0);

        let freed = book.trim_caches_to_fraction(0.0);
        assert!(freed > 0);
        assert_eq!(book.cached_bytes(), 0);

        let _ = face.shape("epsilon zeta eta theta", 14.0)?;
        let _ = face.rasterizer()?.rasterize_cached(2, 24.0)?;
        assert!(book.cached_bytes() > 0);

        let coordinator = MemoryCoordinator::with_refresh_interval(
            Arc::new(FixedProbe(SystemMemorySnapshot {
                total_bytes: 1_000_000,
                available_bytes: 10_000,
                process_rss_bytes: None,
                cgroup_limit_bytes: None,
                cgroup_current_bytes: None,
                psi_some_avg10_millipct: None,
            })),
            std::time::Duration::ZERO,
        );
        book.register_with_coordinator(&coordinator);
        let level = coordinator.refresh_and_enforce();
        assert_eq!(level, docsight_core::PressureLevel::Critical);
        assert_eq!(book.cached_bytes(), 0);
        Ok(())
    }

    #[test]
    fn inventory_and_resolution_report_exact_substitute_and_unavailable()
    -> Result<(), DocsightError> {
        let strict = FontBook::build_bundled(false)?;
        let report = strict.font_doctor_report(&[
            FontResolutionRequest {
                family: "Liberation Sans".to_owned(),
                bold: false,
                italic: false,
                alt_name: None,
            },
            FontResolutionRequest {
                family: "NonExistentFamilyXYZ".to_owned(),
                bold: false,
                italic: false,
                alt_name: None,
            },
        ])?;
        assert!(!report.faces.is_empty());
        assert!(
            report
                .faces
                .iter()
                .all(|f| f.source == FontSourceKind::Bundled)
        );
        assert!(report.faces.iter().any(|f| f.script_tags.contains(&"Latn")));
        let mut sorted = report.faces.clone();
        sorted.sort_by(|l, r| {
            (l.family.to_lowercase(), l.bold, l.italic, &l.sha256).cmp(&(
                r.family.to_lowercase(),
                r.bold,
                r.italic,
                &r.sha256,
            ))
        });
        assert_eq!(report.faces, sorted);
        assert_eq!(report.resolutions.len(), 2);
        assert_eq!(report.resolutions[0].status, FontResolutionStatus::Exact);
        assert_eq!(
            report.resolutions[1].status,
            FontResolutionStatus::Unavailable
        );

        let normalized = FontBook::build_bundled(true)?;
        let norm_report = normalized.font_doctor_report(&[
            FontResolutionRequest {
                family: "Arial".to_owned(),
                bold: false,
                italic: false,
                alt_name: None,
            },
            FontResolutionRequest {
                family: "DejaVu Sans".to_owned(),
                bold: false,
                italic: false,
                alt_name: None,
            },
        ])?;
        assert_eq!(
            norm_report.resolutions[0].status,
            FontResolutionStatus::Substitute
        );
        assert_eq!(
            norm_report.resolutions[0].resolved.as_deref(),
            Some("DejaVu Sans")
        );
        assert_eq!(
            norm_report.resolutions[1].status,
            FontResolutionStatus::Exact
        );
        Ok(())
    }
}
