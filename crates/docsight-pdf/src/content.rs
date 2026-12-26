use crate::font::{FontProgram, GlyphOutline, GlyphRef};
use crate::syntax::{ObjectRef, Value, malformed};
use docsight_core::{DocsightError, ErrorLocation, FxHashMap, FxHashSet, FxHasher, Rect};
use sha2::{Digest, Sha256};
use smallvec::SmallVec;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::Hasher;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct ClipId(pub u32);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct OutlineId(pub u32);

pub(crate) type ClipStack = SmallVec<[ClipId; 4]>;

#[derive(Clone, Debug, Default)]
pub(crate) struct ClipArena {
    entries: Vec<ClipRegion>,
    index: FxHashMap<u64, SmallVec<[ClipId; 1]>>,
}

impl ClipArena {
    pub(crate) fn intern(&mut self, clip: ClipRegion) -> Result<ClipId, DocsightError> {
        let hash = hash_clip(&clip);
        if let Some(bucket) = self.index.get(&hash) {
            for &id in bucket {
                if let Some(existing) = self.get(id)
                    && clips_bitwise_eq(existing, &clip)
                {
                    return Ok(id);
                }
            }
        }
        let raw_id =
            u32::try_from(self.entries.len()).map_err(|_| DocsightError::ResourceLimit {
                resource: "interned PDF clip regions".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        self.entries.push(clip);
        let id = ClipId(raw_id);
        self.index.entry(hash).or_default().push(id);
        Ok(id)
    }

    pub(crate) fn get(&self, id: ClipId) -> Option<&ClipRegion> {
        self.entries.get(id.0 as usize)
    }
}

fn hash_clip(clip: &ClipRegion) -> u64 {
    let mut hasher = FxHasher::default();
    hasher.write_u8(u8::from(clip.even_odd));
    hasher.write_usize(clip.polygons.len());
    for polygon in &clip.polygons {
        hasher.write_usize(polygon.len());
        for point in polygon {
            hasher.write_u32(point.x.to_bits());
            hasher.write_u32(point.y.to_bits());
        }
    }
    hasher.finish()
}

fn clips_bitwise_eq(left: &ClipRegion, right: &ClipRegion) -> bool {
    if left.even_odd != right.even_odd || left.polygons.len() != right.polygons.len() {
        return false;
    }
    left.polygons.iter().zip(&right.polygons).all(|(lp, rp)| {
        lp.len() == rp.len()
            && lp
                .iter()
                .zip(rp)
                .all(|(a, b)| a.x.to_bits() == b.x.to_bits() && a.y.to_bits() == b.y.to_bits())
    })
}

#[derive(Clone, Debug, Default)]
pub(crate) struct OutlineArena {
    entries: Vec<GlyphOutline>,
    font_ids: FxHashMap<String, u32>,
    by_font_glyph: FxHashMap<(u32, u32), OutlineId>,
}

impl OutlineArena {
    pub(crate) fn font_id(&mut self, sha256: &str) -> Result<u32, DocsightError> {
        if let Some(&id) = self.font_ids.get(sha256) {
            return Ok(id);
        }
        let raw_id =
            u32::try_from(self.font_ids.len()).map_err(|_| DocsightError::ResourceLimit {
                resource: "interned PDF fonts".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        self.font_ids.insert(sha256.to_owned(), raw_id);
        Ok(raw_id)
    }

    pub(crate) fn intern_font_glyph(
        &mut self,
        font_id: u32,
        glyph_key: u32,
        load: impl FnOnce() -> Result<GlyphOutline, DocsightError>,
    ) -> Result<GlyphRef, DocsightError> {
        if let Some(&outline_id) = self.by_font_glyph.get(&(font_id, glyph_key))
            && let Some(outline) = self.get(outline_id)
        {
            return Ok(GlyphRef {
                outline: outline_id,
                advance: outline.advance,
                units_per_em: outline.units_per_em,
            });
        }
        let outline = load()?;
        let advance = outline.advance;
        let units_per_em = outline.units_per_em;
        let raw_id =
            u32::try_from(self.entries.len()).map_err(|_| DocsightError::ResourceLimit {
                resource: "interned PDF glyph outlines".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        self.entries.push(outline);
        let outline_id = OutlineId(raw_id);
        self.by_font_glyph.insert((font_id, glyph_key), outline_id);
        Ok(GlyphRef {
            outline: outline_id,
            advance,
            units_per_em,
        })
    }

    pub(crate) fn get(&self, id: OutlineId) -> Option<&GlyphOutline> {
        self.entries.get(id.0 as usize)
    }
}

pub const MAX_OPERATIONS: usize = 1_000_000;
const MAX_CID_TO_GID_ENTRIES: usize = 65_536;
const MAX_GRAPHICS_DEPTH: usize = 64;
const MAX_PATH_SEGMENTS: usize = 100_000;
const MAX_OPERANDS: usize = 100_000;
const MAX_STRING_DEPTH: usize = 64;
const MAX_DASH_ENTRIES: usize = 1_024;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Point {
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Color {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Paint {
    pub color: Color,
    pub alpha: f32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LineCap {
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LineJoin {
    Miter,
    Round,
    Bevel,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StrokeStyle {
    pub width: f32,
    pub cap: LineCap,
    pub join: LineJoin,
    pub miter_limit: f32,
    pub dash: Vec<f32>,
    pub dash_phase: f32,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ExtGraphicsState {
    pub fill_alpha: Option<f32>,
    pub stroke_alpha: Option<f32>,
    pub line_width: Option<f32>,
    pub line_cap: Option<LineCap>,
    pub line_join: Option<LineJoin>,
    pub miter_limit: Option<f32>,
    pub dash: Option<(Vec<f32>, f32)>,
    pub font: Option<(Rc<FontInfo>, f32)>,
    pub ignored_keys: BTreeSet<String>,
    pub blend_modes: Option<Vec<String>>,
    pub soft_mask: Option<bool>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum VisualIssue {
    ExtGraphicsState(String),
    SoftMask,
    BlendMode(String),
    ColorSpace(String),
    Pattern(String),
    Shading(String),
    TextClip,
    NegativeFontSize,
    NonUniformStroke,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PathSegment {
    Move(Point),
    Line(Point),
    Cubic(Point, Point, Point),
    Close,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClipRegion {
    pub polygons: Vec<Vec<Point>>,
    pub even_odd: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PageTransform {
    pub x0: f32,
    pub y0: f32,
    pub raw_width: f32,
    pub raw_height: f32,
    pub rotation: u16,
    pub user_unit: f32,
}

impl PageTransform {
    pub(crate) fn from_box(
        x0: f32,
        y0: f32,
        raw_width: f32,
        raw_height: f32,
        rotation: u16,
        user_unit: f32,
    ) -> Self {
        Self {
            x0,
            y0,
            raw_width,
            raw_height,
            rotation,
            user_unit,
        }
    }

    pub(crate) fn scaled_width(self) -> f32 {
        self.raw_width * self.user_unit
    }

    pub(crate) fn scaled_height(self) -> f32 {
        self.raw_height * self.user_unit
    }

    pub(crate) fn width_pt(self) -> f32 {
        if matches!(self.rotation, 90 | 270) {
            self.scaled_height()
        } else {
            self.scaled_width()
        }
    }

    pub(crate) fn height_pt(self) -> f32 {
        if matches!(self.rotation, 90 | 270) {
            self.scaled_width()
        } else {
            self.scaled_height()
        }
    }

    pub(crate) fn pdf_to_public(self, point: Point) -> Point {
        let su = (point.x - self.x0) * self.user_unit;
        let sv = (point.y - self.y0) * self.user_unit;
        let width = self.scaled_width();
        let height = self.scaled_height();
        match self.rotation {
            90 => Point { x: sv, y: su },
            180 => Point {
                x: width - su,
                y: sv,
            },
            270 => Point {
                x: height - sv,
                y: width - su,
            },
            _ => Point {
                x: su,
                y: height - sv,
            },
        }
    }

    pub(crate) fn public_to_pdf(self, point: Point) -> Point {
        let width = self.scaled_width();
        let height = self.scaled_height();
        let (su, sv) = match self.rotation {
            90 => (point.y, point.x),
            180 => (width - point.x, point.y),
            270 => (width - point.y, height - point.x),
            _ => (point.x, height - point.y),
        };
        Point {
            x: self.x0 + su / self.user_unit,
            y: self.y0 + sv / self.user_unit,
        }
    }

    pub(crate) fn transform_rect(
        self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
    ) -> Result<Rect, DocsightError> {
        let corners = [
            self.pdf_to_public(Point { x: x0, y: y0 }),
            self.pdf_to_public(Point { x: x1, y: y0 }),
            self.pdf_to_public(Point { x: x0, y: y1 }),
            self.pdf_to_public(Point { x: x1, y: y1 }),
        ];
        let min_x = corners.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
        let min_y = corners.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
        let max_x = corners
            .iter()
            .map(|p| p.x)
            .fold(f32::NEG_INFINITY, f32::max);
        let max_y = corners
            .iter()
            .map(|p| p.y)
            .fold(f32::NEG_INFINITY, f32::max);
        Rect::new(min_x, min_y, max_x, max_y)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TextRun {
    pub text: String,
    pub bbox: Rect,
    pub baseline_x: f32,
    pub baseline_y: f32,
    pub rotation: u16,
    pub font_size: f32,
    pub font_name: String,
    pub bold: bool,
    pub argb: u32,
    pub stroke_argb: u32,
    pub stroke_style: StrokeStyle,
    pub render_mode: u8,
    pub mirrored_x: bool,
    pub source_offset: u64,
    pub source_length: u64,
    pub clips: ClipStack,
    pub glyphs: Vec<GlyphRef>,
    pub visual_issues: Vec<VisualIssue>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum DisplayCommand {
    Text(usize),
    Image {
        image: Option<std::sync::Arc<docsight_core::DecodedImage>>,
        width: u32,
        height: u32,
        bbox: Rect,
        resource_name: String,
        matrix: Matrix,
        page_transform: PageTransform,
        fill_alpha: f32,
        clips: ClipStack,
        visual_issues: Vec<VisualIssue>,
    },
    Fill {
        path: Vec<PathSegment>,
        paint: Paint,
        even_odd: bool,
        clips: ClipStack,
        visual_issues: Vec<VisualIssue>,
    },
    Stroke {
        path: Vec<PathSegment>,
        paint: Paint,
        style: StrokeStyle,
        clips: ClipStack,
        visual_issues: Vec<VisualIssue>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct FontInfo {
    pub bold: bool,
    pub base_font: String,
    decoder: FontDecoder,
    cid_widths: Option<CidWidths>,
    simple_widths: Option<[f32; 256]>,
    pub outline: Option<Rc<FontProgram>>,
    cid_identity: bool,
    cid_to_gid: Option<Rc<Vec<u16>>>,
}

#[derive(Clone, Debug)]
struct CidWidths {
    default: f32,
    widths: BTreeMap<u16, f32>,
}

#[cfg(test)]
const MAX_CACHED_FONTS: usize = 256;
#[cfg(test)]
const MAX_CACHED_FONT_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct FontCacheKey {
    reference: ObjectRef,
    stream_digest: [u8; 32],
}

enum RefCacheState {
    Single([u8; 32]),
    Multiple,
}

struct FontCacheEntry {
    seq: u64,
    bytes: usize,
    font: Rc<FontInfo>,
}

struct FontCacheState {
    entries: BTreeMap<FontCacheKey, FontCacheEntry>,
    order: BTreeMap<u64, FontCacheKey>,
    by_reference: BTreeMap<ObjectRef, RefCacheState>,
    bytes: usize,
    next_seq: u64,
}

impl FontCacheState {
    fn touch(&mut self, key: &FontCacheKey) -> Option<Rc<FontInfo>> {
        let (old_seq, old_bytes, new_bytes, font) = {
            let entry = self.entries.get_mut(key)?;
            let new_bytes = font_cache_size(&entry.font);
            let old_bytes = entry.bytes;
            let old_seq = entry.seq;
            entry.bytes = new_bytes;
            let next = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            entry.seq = next;
            (old_seq, old_bytes, new_bytes, Rc::clone(&entry.font))
        };
        self.order.remove(&old_seq);
        self.order.insert(self.next_seq.wrapping_sub(1), *key);
        self.bytes = self
            .bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        Some(font)
    }

    fn refresh_all_sizes(&mut self) {
        let mut total = 0_usize;
        for entry in self.entries.values_mut() {
            let size = font_cache_size(&entry.font);
            entry.bytes = size;
            total = total.saturating_add(size);
        }
        self.bytes = total;
    }

    fn remove_key(&mut self, key: &FontCacheKey) -> Option<FontCacheEntry> {
        let removed = self.entries.remove(key)?;
        self.order.remove(&removed.seq);
        self.bytes = self.bytes.saturating_sub(removed.bytes);
        match self.by_reference.get(&key.reference) {
            Some(RefCacheState::Single(digest)) if *digest == key.stream_digest => {
                self.by_reference.remove(&key.reference);
            }
            Some(RefCacheState::Multiple) => {
                let remaining: Vec<[u8; 32]> = self
                    .entries
                    .keys()
                    .filter(|candidate| candidate.reference == key.reference)
                    .map(|candidate| candidate.stream_digest)
                    .collect();
                match remaining.as_slice() {
                    [] => {
                        self.by_reference.remove(&key.reference);
                    }
                    [single] => {
                        self.by_reference
                            .insert(key.reference, RefCacheState::Single(*single));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Some(removed)
    }
}

pub(crate) struct FontCache {
    state: RefCell<FontCacheState>,
    max_entries: usize,
    max_bytes: usize,
    max_font_bytes: usize,
}

impl FontCache {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_limits(MAX_CACHED_FONTS, MAX_CACHED_FONT_BYTES)
    }

    #[cfg(test)]
    pub(crate) fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        Self::with_budget(max_entries, max_bytes, crate::font::MAX_FONT_BYTES)
    }

    pub(crate) fn with_budget(max_entries: usize, max_bytes: usize, max_font_bytes: usize) -> Self {
        Self {
            state: RefCell::new(FontCacheState {
                entries: BTreeMap::new(),
                order: BTreeMap::new(),
                by_reference: BTreeMap::new(),
                bytes: 0,
                next_seq: 0,
            }),
            max_entries,
            max_bytes,
            max_font_bytes,
        }
    }

    pub(crate) fn max_font_bytes(&self) -> usize {
        self.max_font_bytes
    }

    #[cfg(test)]
    fn get(&self, reference: ObjectRef, stream_digest: [u8; 32]) -> Option<Rc<FontInfo>> {
        self.state.borrow_mut().touch(&FontCacheKey {
            reference,
            stream_digest,
        })
    }

    fn get_by_reference(&self, reference: ObjectRef) -> Option<Rc<FontInfo>> {
        let mut state = self.state.borrow_mut();
        let digest = match state.by_reference.get(&reference)? {
            RefCacheState::Single(digest) => *digest,
            RefCacheState::Multiple => return None,
        };
        state.touch(&FontCacheKey {
            reference,
            stream_digest: digest,
        })
    }

    fn insert(&self, reference: ObjectRef, stream_digest: [u8; 32], font: Rc<FontInfo>) {
        if self.max_entries == 0 || self.max_bytes == 0 {
            return;
        }
        let key = FontCacheKey {
            reference,
            stream_digest,
        };
        let size = font_cache_size(&font);
        let mut state = self.state.borrow_mut();
        state.remove_key(&key);
        if size > self.max_bytes {
            return;
        }
        if state.entries.len() >= self.max_entries
            || state.bytes.saturating_add(size) > self.max_bytes
        {
            state.refresh_all_sizes();
        }
        while state.entries.len() >= self.max_entries
            || state.bytes.saturating_add(size) > self.max_bytes
        {
            let Some((_, oldest_key)) = state.order.pop_first() else {
                break;
            };
            state.remove_key(&oldest_key);
        }
        let seq = state.next_seq;
        state.next_seq = state.next_seq.wrapping_add(1);
        state.order.insert(seq, key);
        state.entries.insert(
            key,
            FontCacheEntry {
                seq,
                bytes: size,
                font,
            },
        );
        state.bytes = state.bytes.saturating_add(size);
        match state.by_reference.get(&reference) {
            None => {
                state
                    .by_reference
                    .insert(reference, RefCacheState::Single(stream_digest));
            }
            Some(RefCacheState::Single(existing)) if *existing == stream_digest => {}
            Some(_) => {
                state
                    .by_reference
                    .insert(reference, RefCacheState::Multiple);
            }
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.state.borrow().entries.len()
    }

    #[cfg(test)]
    fn accounted_bytes(&self) -> usize {
        self.state.borrow().bytes
    }
}

fn font_stream_digest(font: &FontInfo) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"docsight-pdf-font-cache/v1");
    if let Some(outline) = &font.outline {
        digest.update(b"stream");
        digest.update(outline.sha256().as_bytes());
    } else {
        digest.update(b"base");
        digest.update(font.base_font.as_bytes());
        digest.update([u8::from(font.bold)]);
    }
    digest.finalize().into()
}

fn font_cache_size(font: &FontInfo) -> usize {
    let decoder = match &font.decoder {
        FontDecoder::Ascii | FontDecoder::WinAnsi => 0,
        FontDecoder::Simple(_encoding) => std::mem::size_of::<SimpleEncoding>()
            .saturating_add(std::mem::size_of::<Rc<SimpleEncoding>>()),
        FontDecoder::GlyphIdentity(program) => program.cache_size(),
        FontDecoder::ToUnicode(map) => map.byte_size(),
    };
    let outline = font
        .outline
        .as_ref()
        .map(|program| program.cache_size())
        .unwrap_or_default();
    let widths = font
        .cid_widths
        .as_ref()
        .map(|widths| {
            widths
                .widths
                .len()
                .saturating_mul(std::mem::size_of::<(u16, f32)>())
        })
        .unwrap_or_default();
    let cid_to_gid = font
        .cid_to_gid
        .as_ref()
        .map(|table| table.len().saturating_mul(std::mem::size_of::<u16>()))
        .unwrap_or_default();
    font.base_font
        .len()
        .saturating_add(decoder)
        .saturating_add(outline)
        .saturating_add(widths)
        .saturating_add(cid_to_gid)
        .saturating_add(std::mem::size_of::<FontInfo>())
}

#[derive(Clone, Debug)]
enum FontDecoder {
    Ascii,
    WinAnsi,
    Simple(Rc<SimpleEncoding>),
    GlyphIdentity(Rc<FontProgram>),
    ToUnicode(ToUnicodeMap),
}

#[derive(Debug)]
struct SimpleEncoding {
    characters: [Option<char>; 256],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ToUnicodeEntry {
    code: u32,
    target_offset: u32,
    target_len: u32,
}

#[derive(Clone, Debug)]
struct ToUnicodeTable {
    code_len: usize,
    entries: Vec<ToUnicodeEntry>,
}

#[derive(Clone, Debug)]
struct ToUnicodeMap {
    tables: SmallVec<[ToUnicodeTable; 2]>,
    arena: String,
    min_code_len: usize,
}

impl ToUnicodeMap {
    fn byte_size(&self) -> usize {
        self.arena
            .len()
            .saturating_add(self.tables.iter().fold(0_usize, |total, table| {
                total
                    .saturating_add(std::mem::size_of::<ToUnicodeTable>())
                    .saturating_add(
                        table
                            .entries
                            .len()
                            .saturating_mul(std::mem::size_of::<ToUnicodeEntry>()),
                    )
            }))
    }
}

#[derive(Clone, Debug)]
pub(crate) enum XObjectEntry {
    Image(std::sync::Arc<docsight_core::DecodedImage>),
    ImageMetadata { width: u32, height: u32 },
    Form(Rc<FormXObject>),
    Recursive,
}

#[derive(Clone, Debug)]
pub(crate) struct FormXObject {
    pub content: Vec<u8>,
    pub matrix: [f32; 6],
    pub bbox: [f32; 4],
    pub reference: Option<ObjectRef>,
    pub raw_resources: Rc<BTreeMap<String, Value>>,
    pub resources: ContentResources,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ContentResources {
    pub fonts: BTreeMap<String, Rc<FontInfo>>,
    pub ext_graphics_states: BTreeMap<String, ExtGraphicsState>,
}

pub(crate) struct ParsedContent {
    pub commands: Vec<DisplayCommand>,
    pub text_runs: Vec<TextRun>,
    pub clip_arena: ClipArena,
    pub outline_arena: OutlineArena,
    pub used_xobjects: BTreeSet<String>,
    pub approximated_font: bool,
    pub total_text_codes: u64,
    pub unmapped_text_codes: u64,
    pub invisible_text_glyphs: u64,
    pub visible_non_ws_chars: u64,
    pub operations: usize,
    pub page_visual_issues: Vec<VisualIssue>,
}

pub(crate) const MAX_FORM_XOBJECT_DEPTH: usize = 12;

pub(crate) enum ContentError {
    Parse(DocsightError),
    Resolver(DocsightError),
}

pub(crate) fn parse_content(
    bytes: &[u8],
    page_transform: PageTransform,
    resources: &ContentResources,
    raw_resources: &Rc<BTreeMap<String, Value>>,
    resolve_xobject: &impl Fn(
        &str,
        &Rc<BTreeMap<String, Value>>,
        &BTreeSet<ObjectRef>,
    ) -> Result<Option<XObjectEntry>, DocsightError>,
) -> Result<ParsedContent, ContentError> {
    let mut error_location = ErrorLocation::default();
    let mut clip_arena = ClipArena::default();
    let mut outline_arena = OutlineArena::default();
    let mut visited = BTreeSet::new();
    let mut resolver_failed = false;
    let mut parsed = parse_content_inner(
        bytes,
        page_transform,
        resources,
        raw_resources,
        GraphicsState::default(),
        0,
        &mut visited,
        resolve_xobject,
        &mut resolver_failed,
        &mut clip_arena,
        &mut outline_arena,
        &mut error_location,
    )
    .map_err(|error| {
        if resolver_failed {
            ContentError::Resolver(error)
        } else {
            ContentError::Parse(error.with_error_location(error_location))
        }
    })?;
    parsed.clip_arena = clip_arena;
    parsed.outline_arena = outline_arena;
    Ok(parsed)
}

#[allow(clippy::too_many_arguments)]
fn parse_content_inner(
    bytes: &[u8],
    page_transform: PageTransform,
    content_resources: &ContentResources,
    raw_resources: &Rc<BTreeMap<String, Value>>,
    initial_state: GraphicsState,
    depth: usize,
    visited: &mut BTreeSet<ObjectRef>,
    resolve_xobject: &impl Fn(
        &str,
        &Rc<BTreeMap<String, Value>>,
        &BTreeSet<ObjectRef>,
    ) -> Result<Option<XObjectEntry>, DocsightError>,
    resolver_failed: &mut bool,
    clip_arena: &mut ClipArena,
    outline_arena: &mut OutlineArena,
    error_location: &mut ErrorLocation,
) -> Result<ParsedContent, DocsightError> {
    let fonts = &content_resources.fonts;
    let ext_graphics_states = &content_resources.ext_graphics_states;
    let mut local_xobjects: BTreeMap<String, XObjectEntry> = BTreeMap::new();
    let mut used_xobjects: BTreeSet<String> = BTreeSet::new();
    let mut lexer = ContentLexer::new(bytes);
    let mut operands = Vec::new();
    let mut state = initial_state;
    let mut stack = Vec::new();
    let mut path = Vec::new();
    let mut commands = Vec::new();
    let mut text_runs = Vec::new();
    let mut in_text = false;
    let mut marked_content_depth = 0usize;
    let mut operations = 0usize;
    let mut approximated_font = false;
    let mut total_text_codes = 0_u64;
    let mut unmapped_text_codes = 0_u64;
    let mut invisible_text_glyphs = 0_u64;
    let mut visible_non_ws_chars = 0_u64;
    let mut page_visual_issues: BTreeSet<VisualIssue> = BTreeSet::new();
    let mut inline_image = false;
    loop {
        let token_offset = lexer.cursor as u64;
        error_location.operator = None;
        error_location.offset = Some(token_offset);
        let Some(token) = lexer.next_token()? else {
            break;
        };
        match token {
            ContentToken::Operand(value) => {
                if operands.len() >= MAX_OPERANDS {
                    return Err(DocsightError::ResourceLimit {
                        resource: "PDF content operands".to_owned(),
                        limit: MAX_OPERANDS as u64,
                    });
                }
                operands.push(value);
            }
            ContentToken::Operator(operator, token_start, token_end) => {
                operations += 1;
                if operations > MAX_OPERATIONS {
                    return Err(DocsightError::ResourceLimit {
                        resource: "PDF content operations".to_owned(),
                        limit: MAX_OPERATIONS as u64,
                    });
                }
                let anchor_offset = token_start as u64;
                let anchor_length = (token_end - token_start) as u64;
                error_location.operator = Some(operator.clone());
                error_location.offset = Some(anchor_offset);
                match operator.as_str() {
                    "BX" | "EX" => {
                        require_empty(&operands, &operator)?;
                    }
                    "BI" => {
                        require_empty(&operands, &operator)?;
                        inline_image = true;
                    }
                    "ID" => {
                        if !inline_image {
                            return Err(DocsightError::UnsupportedFeature {
                                feature: "PDF inline image data marker outside BI/ID/EI".to_owned(),
                            });
                        }
                        validate_inline_image_dictionary(&operands)?;
                        return Err(DocsightError::UnsupportedFeature {
                            feature: "PDF inline image data".to_owned(),
                        });
                    }
                    "q" => {
                        require_empty(&operands, &operator)?;
                        if stack.len() >= MAX_GRAPHICS_DEPTH {
                            return Err(DocsightError::ResourceLimit {
                                resource: "PDF graphics state depth".to_owned(),
                                limit: MAX_GRAPHICS_DEPTH as u64,
                            });
                        }
                        stack.push(state.clone());
                    }
                    "Q" => {
                        require_empty(&operands, &operator)?;
                        state = stack
                            .pop()
                            .ok_or_else(|| malformed("unbalanced Q operator"))?;
                    }
                    "cm" => {
                        let values = numbers(&operands, 6, &operator)?;
                        state.ctm = Matrix::new(
                            values[0], values[1], values[2], values[3], values[4], values[5],
                        )
                        .concat(state.ctm);
                        if !state.ctm.is_finite() {
                            return Err(malformed("cm operator produced a non-finite matrix"));
                        }
                    }
                    "w" => {
                        let values = numbers(&operands, 1, &operator)?;
                        if values[0] < 0.0 {
                            return Err(malformed("line width must be non-negative"));
                        }
                        state.line_width = values[0];
                    }
                    "rg" => {
                        let values = numbers(&operands, 3, &operator)?;
                        state.fill_color_space = ColorSpace::Rgb;
                        state.fill_color = rgb(values[0], values[1], values[2])?;
                        state.fill_pattern = None;
                    }
                    "RG" => {
                        let values = numbers(&operands, 3, &operator)?;
                        state.stroke_color_space = ColorSpace::Rgb;
                        state.stroke_color = rgb(values[0], values[1], values[2])?;
                        state.stroke_pattern = None;
                    }
                    "g" => {
                        let values = numbers(&operands, 1, &operator)?;
                        state.fill_color_space = ColorSpace::Gray;
                        state.fill_color = rgb(values[0], values[0], values[0])?;
                        state.fill_pattern = None;
                    }
                    "G" => {
                        let values = numbers(&operands, 1, &operator)?;
                        state.stroke_color_space = ColorSpace::Gray;
                        state.stroke_color = rgb(values[0], values[0], values[0])?;
                        state.stroke_pattern = None;
                    }
                    "k" => {
                        let values = numbers(&operands, 4, &operator)?;
                        state.fill_color_space = ColorSpace::Cmyk;
                        state.fill_color = cmyk(values[0], values[1], values[2], values[3])?;
                        state.fill_pattern = None;
                    }
                    "K" => {
                        let values = numbers(&operands, 4, &operator)?;
                        state.stroke_color_space = ColorSpace::Cmyk;
                        state.stroke_color = cmyk(values[0], values[1], values[2], values[3])?;
                        state.stroke_pattern = None;
                    }
                    "cs" | "CS" => {
                        if operands.len() != 1 {
                            return Err(malformed(format!(
                                "{operator} requires one color-space name"
                            )));
                        }
                        let color_space = ColorSpace::parse(name(&operands[0], &operator)?);
                        if operator == "cs" {
                            state.fill_color_space = color_space;
                            state.fill_pattern = None;
                        } else {
                            state.stroke_color_space = color_space;
                            state.stroke_pattern = None;
                        }
                    }
                    "sc" | "SC" | "scn" | "SCN" => {
                        let patterns: Vec<String> = operands
                            .iter()
                            .filter_map(|value| match value {
                                ContentValue::Name(name) => Some(name.clone()),
                                _ => None,
                            })
                            .collect();
                        if !patterns.is_empty() {
                            for pattern in patterns {
                                if matches!(operator.as_str(), "sc" | "scn") {
                                    state.fill_pattern = Some(pattern);
                                } else {
                                    state.stroke_pattern = Some(pattern);
                                }
                            }
                        } else {
                            let values = operands
                                .iter()
                                .map(|value| number(value, &operator))
                                .collect::<Result<Vec<_>, _>>()?;
                            let color_space = if matches!(operator.as_str(), "sc" | "scn") {
                                &state.fill_color_space
                            } else {
                                &state.stroke_color_space
                            };
                            let color = color_space.color(&values, &operator)?;
                            if matches!(operator.as_str(), "sc" | "scn") {
                                state.fill_color = color;
                                state.fill_pattern = None;
                            } else {
                                state.stroke_color = color;
                                state.stroke_pattern = None;
                            }
                        }
                    }
                    "m" => {
                        let values = numbers(&operands, 2, &operator)?;
                        path.push(PathSegment::Move(public_point(
                            state.ctm.transform(values[0], values[1]),
                            page_transform,
                        )?));
                    }
                    "l" => {
                        let values = numbers(&operands, 2, &operator)?;
                        require_open_subpath(&path, &operator)?;
                        path.push(PathSegment::Line(public_point(
                            state.ctm.transform(values[0], values[1]),
                            page_transform,
                        )?));
                    }
                    "c" => {
                        let values = numbers(&operands, 6, &operator)?;
                        require_open_subpath(&path, &operator)?;
                        path.push(PathSegment::Cubic(
                            public_point(
                                state.ctm.transform(values[0], values[1]),
                                page_transform,
                            )?,
                            public_point(
                                state.ctm.transform(values[2], values[3]),
                                page_transform,
                            )?,
                            public_point(
                                state.ctm.transform(values[4], values[5]),
                                page_transform,
                            )?,
                        ));
                    }
                    "v" => {
                        let values = numbers(&operands, 4, &operator)?;
                        let first = current_path_point(&path)?;
                        require_open_subpath(&path, &operator)?;
                        path.push(PathSegment::Cubic(
                            first,
                            public_point(
                                state.ctm.transform(values[0], values[1]),
                                page_transform,
                            )?,
                            public_point(
                                state.ctm.transform(values[2], values[3]),
                                page_transform,
                            )?,
                        ));
                    }
                    "y" => {
                        let values = numbers(&operands, 4, &operator)?;
                        let end = public_point(
                            state.ctm.transform(values[2], values[3]),
                            page_transform,
                        )?;
                        require_open_subpath(&path, &operator)?;
                        path.push(PathSegment::Cubic(
                            public_point(
                                state.ctm.transform(values[0], values[1]),
                                page_transform,
                            )?,
                            end,
                            end,
                        ));
                    }
                    "re" => {
                        let values = numbers(&operands, 4, &operator)?;
                        append_rectangle(&mut path, &state.ctm, page_transform, &values)?;
                    }
                    "h" => {
                        require_empty(&operands, &operator)?;
                        if path.is_empty() {
                            return Err(malformed("h requires a current subpath"));
                        }
                        if !matches!(path.last(), Some(PathSegment::Close)) {
                            require_open_subpath(&path, &operator)?;
                            path.push(PathSegment::Close);
                        }
                    }
                    "S" | "s" => {
                        require_empty(&operands, &operator)?;
                        if operator == "s" {
                            path.push(PathSegment::Close);
                        }
                        if path.is_empty() {
                            return Err(malformed("stroke operator has no current path"));
                        }
                        let width = state.ctm.stroke_width(state.line_width)?;
                        commit_pending_clip(&mut state, clip_arena)?;
                        commands.push(DisplayCommand::Stroke {
                            path: std::mem::take(&mut path),
                            paint: state.stroke_paint(),
                            style: state.stroke_style(
                                width,
                                state.ctm.stroke_scale()?,
                                page_transform.user_unit,
                            ),
                            clips: state.clips.clone(),
                            visual_issues: state.visual_issues(PaintScope::Stroke),
                        });
                    }
                    "f" | "F" | "f*" => {
                        require_empty(&operands, &operator)?;
                        if path.is_empty() {
                            return Err(malformed("fill operator has no current path"));
                        }
                        commit_pending_clip(&mut state, clip_arena)?;
                        commands.push(DisplayCommand::Fill {
                            path: std::mem::take(&mut path),
                            paint: state.fill_paint(),
                            even_odd: operator == "f*",
                            clips: state.clips.clone(),
                            visual_issues: state.visual_issues(PaintScope::Fill),
                        });
                    }
                    "B" | "B*" | "b" | "b*" => {
                        require_empty(&operands, &operator)?;
                        if path.is_empty() {
                            return Err(malformed(
                                "combined fill and stroke operator has no current path",
                            ));
                        }
                        if matches!(operator.as_str(), "b" | "b*") {
                            path.push(PathSegment::Close);
                        }
                        commit_pending_clip(&mut state, clip_arena)?;
                        let even_odd = matches!(operator.as_str(), "B*" | "b*");
                        let stroke_path = path.clone();
                        let width = state.ctm.stroke_width(state.line_width)?;
                        commands.push(DisplayCommand::Fill {
                            path: std::mem::take(&mut path),
                            paint: state.fill_paint(),
                            even_odd,
                            clips: state.clips.clone(),
                            visual_issues: state.visual_issues(PaintScope::Fill),
                        });
                        commands.push(DisplayCommand::Stroke {
                            path: stroke_path,
                            paint: state.stroke_paint(),
                            style: state.stroke_style(
                                width,
                                state.ctm.stroke_scale()?,
                                page_transform.user_unit,
                            ),
                            clips: state.clips.clone(),
                            visual_issues: state.visual_issues(PaintScope::Stroke),
                        });
                    }
                    "n" => {
                        require_empty(&operands, &operator)?;
                        commit_pending_clip(&mut state, clip_arena)?;
                        path.clear();
                    }
                    "BT" => {
                        require_empty(&operands, &operator)?;
                        if in_text {
                            return Err(malformed("nested BT operator"));
                        }
                        in_text = true;
                        state.text.matrix = Matrix::identity();
                        state.text.line_matrix = Matrix::identity();
                    }
                    "ET" => {
                        require_empty(&operands, &operator)?;
                        if !in_text {
                            return Err(malformed("ET operator outside a text object"));
                        }
                        in_text = false;
                    }
                    "Tf" => {
                        if operands.len() != 2 {
                            return Err(malformed("Tf requires a font name and size"));
                        }
                        let name = name(&operands[0], &operator)?;
                        let size = number(&operands[1], &operator)?;
                        let font = fonts
                            .get(name)
                            .ok_or_else(|| malformed("Tf references an unknown font resource"))?;
                        state.text.font = Some(FontSelection {
                            size,
                            bold: font.bold,
                            font_name: font.base_font.clone(),
                            decoder: font.decoder.clone(),
                            cid_widths: font.cid_widths.clone(),
                            simple_widths: font.simple_widths,
                            outline: font.outline.clone(),
                            cid_identity: font.cid_identity,
                            cid_to_gid: font.cid_to_gid.clone(),
                        });
                        approximated_font |= font.outline.is_none();
                    }
                    "Tm" => {
                        require_text(in_text, &operator)?;
                        let values = numbers(&operands, 6, &operator)?;
                        let matrix = Matrix::new(
                            values[0], values[1], values[2], values[3], values[4], values[5],
                        );
                        validate_text_matrix(&matrix)?;
                        state.text.matrix = matrix;
                        state.text.line_matrix = matrix;
                    }
                    "Td" => {
                        require_text(in_text, &operator)?;
                        let values = numbers(&operands, 2, &operator)?;
                        state.text.line_matrix =
                            state.text.line_matrix.translated(values[0], values[1]);
                        state.text.matrix = state.text.line_matrix;
                    }
                    "TD" => {
                        require_text(in_text, &operator)?;
                        let values = numbers(&operands, 2, &operator)?;
                        state.text.leading = -values[1];
                        state.text.line_matrix =
                            state.text.line_matrix.translated(values[0], values[1]);
                        state.text.matrix = state.text.line_matrix;
                    }
                    "TL" => {
                        state.text.leading = numbers(&operands, 1, &operator)?[0];
                    }
                    "T*" => {
                        require_text(in_text, &operator)?;
                        require_empty(&operands, &operator)?;
                        state.text.line_matrix =
                            state.text.line_matrix.translated(0.0, -state.text.leading);
                        state.text.matrix = state.text.line_matrix;
                    }
                    "Tc" => {
                        state.text.char_spacing = numbers(&operands, 1, &operator)?[0];
                    }
                    "Tw" => {
                        state.text.word_spacing = numbers(&operands, 1, &operator)?[0];
                    }
                    "Tz" => {
                        let value = numbers(&operands, 1, &operator)?[0];
                        if !value.is_finite() {
                            return Err(malformed("text horizontal scale must be finite"));
                        }
                        state.text.horizontal_scale = value / 100.0;
                    }
                    "Ts" => {
                        state.text.rise = numbers(&operands, 1, &operator)?[0];
                    }
                    "Tr" => {
                        let value = numbers(&operands, 1, &operator)?[0];
                        if value.fract() != 0.0 || !(0.0..=7.0).contains(&value) {
                            return Err(malformed("text rendering mode must be between 0 and 7"));
                        }
                        state.text.render_mode = value as u8;
                    }
                    "Tj" => {
                        require_text(in_text, &operator)?;
                        let bytes = string_operand(&operands, &operator)?;
                        append_text(
                            bytes,
                            &mut state,
                            page_transform,
                            anchor_offset,
                            anchor_length,
                            outline_arena,
                            &mut commands,
                            &mut text_runs,
                            &mut total_text_codes,
                            &mut unmapped_text_codes,
                            &mut invisible_text_glyphs,
                            &mut visible_non_ws_chars,
                        )?;
                    }
                    "TJ" => {
                        require_text(in_text, &operator)?;
                        let array = array_operand(&operands, &operator)?;
                        for item in array {
                            match item {
                                ContentValue::String(bytes) => append_text(
                                    bytes,
                                    &mut state,
                                    page_transform,
                                    anchor_offset,
                                    anchor_length,
                                    outline_arena,
                                    &mut commands,
                                    &mut text_runs,
                                    &mut total_text_codes,
                                    &mut unmapped_text_codes,
                                    &mut invisible_text_glyphs,
                                    &mut visible_non_ws_chars,
                                )?,
                                ContentValue::Number(adjustment) => {
                                    let font = state
                                        .text
                                        .font
                                        .as_ref()
                                        .ok_or_else(|| malformed("TJ used before Tf"))?;
                                    let shift = -adjustment / 1000.0
                                        * font.size
                                        * state.text.horizontal_scale;
                                    state.text.matrix = state.text.matrix.translated(shift, 0.0);
                                }
                                _ => {
                                    return Err(malformed("TJ array contains an invalid item"));
                                }
                            }
                        }
                    }
                    "'" => {
                        require_text(in_text, &operator)?;
                        state.text.line_matrix =
                            state.text.line_matrix.translated(0.0, -state.text.leading);
                        state.text.matrix = state.text.line_matrix;
                        let bytes = string_operand(&operands, &operator)?;
                        append_text(
                            bytes,
                            &mut state,
                            page_transform,
                            anchor_offset,
                            anchor_length,
                            outline_arena,
                            &mut commands,
                            &mut text_runs,
                            &mut total_text_codes,
                            &mut unmapped_text_codes,
                            &mut invisible_text_glyphs,
                            &mut visible_non_ws_chars,
                        )?;
                    }
                    "BMC" => {
                        if operands.len() != 1 {
                            return Err(malformed("BMC requires one tag name"));
                        }
                        name(&operands[0], &operator)?;
                        if marked_content_depth >= MAX_GRAPHICS_DEPTH {
                            return Err(DocsightError::ResourceLimit {
                                resource: "PDF marked-content depth".to_owned(),
                                limit: MAX_GRAPHICS_DEPTH as u64,
                            });
                        }
                        marked_content_depth += 1;
                    }
                    "BDC" => {
                        if operands.len() != 2 {
                            return Err(malformed(
                                "BDC requires a tag name and property-list name",
                            ));
                        }
                        name(&operands[0], &operator)?;
                        if !matches!(
                            operands[1],
                            ContentValue::Name(_) | ContentValue::Dictionary
                        ) {
                            return Err(malformed(
                                "BDC property list must be a name or inline dictionary",
                            ));
                        }
                        if marked_content_depth >= MAX_GRAPHICS_DEPTH {
                            return Err(DocsightError::ResourceLimit {
                                resource: "PDF marked-content depth".to_owned(),
                                limit: MAX_GRAPHICS_DEPTH as u64,
                            });
                        }
                        marked_content_depth += 1;
                    }
                    "MP" => {
                        if operands.len() != 1 {
                            return Err(malformed("MP requires one tag name"));
                        }
                        name(&operands[0], &operator)?;
                    }
                    "DP" => {
                        if operands.len() != 2 {
                            return Err(malformed("DP requires a tag name and property-list name"));
                        }
                        name(&operands[0], &operator)?;
                        if !matches!(
                            operands[1],
                            ContentValue::Name(_) | ContentValue::Dictionary
                        ) {
                            return Err(malformed(
                                "DP property list must be a name or inline dictionary",
                            ));
                        }
                    }
                    "EMC" => {
                        require_empty(&operands, &operator)?;
                        marked_content_depth = marked_content_depth
                            .checked_sub(1)
                            .ok_or_else(|| malformed("EMC has no matching BMC or BDC"))?;
                    }
                    "J" | "j" => {
                        let value = numbers(&operands, 1, &operator)?[0];
                        if value.fract() != 0.0 || !(0.0..=2.0).contains(&value) {
                            return Err(malformed(format!(
                                "{operator} line style must be 0, 1, or 2"
                            )));
                        }
                        if operator == "J" {
                            state.line_cap = line_cap(value)?;
                        } else {
                            state.line_join = line_join(value)?;
                        }
                    }
                    "M" => {
                        let value = numbers(&operands, 1, &operator)?[0];
                        if value < 1.0 {
                            return Err(malformed("miter limit must be at least one"));
                        }
                        state.miter_limit = value;
                    }
                    "d" => {
                        if operands.len() != 2 {
                            return Err(malformed("d requires a dash array and phase"));
                        }
                        let dash = match &operands[0] {
                            ContentValue::Array(values) => values,
                            _ => return Err(malformed("d requires an array dash pattern")),
                        };
                        if dash.len() > MAX_DASH_ENTRIES {
                            return Err(DocsightError::ResourceLimit {
                                resource: "PDF dash entries".to_owned(),
                                limit: MAX_DASH_ENTRIES as u64,
                            });
                        }
                        let dash = dash
                            .iter()
                            .map(|value| number(value, &operator))
                            .collect::<Result<Vec<_>, _>>()?;
                        validate_dash_pattern(&dash)?;
                        let phase = number(&operands[1], &operator)?;
                        if phase < 0.0 {
                            return Err(malformed("d dash phase must be non-negative"));
                        }
                        state.dash = dash;
                        state.dash_phase = phase;
                    }
                    "ri" | "i" => {
                        if operator == "ri" {
                            if operands.len() != 1 {
                                return Err(malformed("ri requires one intent name"));
                            }
                            validate_rendering_intent(name(&operands[0], &operator)?)?;
                        } else {
                            let value = numbers(&operands, 1, &operator)?[0];
                            if !(0.0..=100.0).contains(&value) {
                                return Err(malformed("flatness must be between zero and 100"));
                            }
                        }
                    }
                    "Do" => {
                        if operands.len() != 1 {
                            return Err(malformed("Do requires one XObject name"));
                        }
                        let resource_name = name(&operands[0], &operator)?.to_owned();
                        let entry = match local_xobjects.get(&resource_name) {
                            Some(existing) => existing.clone(),
                            None => {
                                let resolved =
                                    match resolve_xobject(&resource_name, raw_resources, visited) {
                                        Ok(Some(resolved)) => resolved,
                                        Ok(None) => {
                                            return Err(malformed(
                                                "Do references an unknown XObject resource",
                                            ));
                                        }
                                        Err(error) => {
                                            *resolver_failed = true;
                                            return Err(error);
                                        }
                                    };
                                if !matches!(resolved, XObjectEntry::Recursive) {
                                    local_xobjects.insert(resource_name.clone(), resolved.clone());
                                    if depth == 0 {
                                        used_xobjects.insert(resource_name.clone());
                                    }
                                }
                                resolved
                            }
                        };
                        match entry {
                            XObjectEntry::Recursive => {
                                return Err(malformed("cycle detected between PDF form XObjects"));
                            }
                            XObjectEntry::Image(image) => {
                                let bbox = transformed_unit_bbox(&state.ctm, page_transform)?;
                                commands.push(DisplayCommand::Image {
                                    image: Some(std::sync::Arc::clone(&image)),
                                    width: image.width,
                                    height: image.height,
                                    bbox,
                                    resource_name,
                                    matrix: state.ctm,
                                    page_transform,
                                    fill_alpha: state.fill_alpha.clamp(0.0, 1.0),
                                    clips: state.clips.clone(),
                                    visual_issues: state.visual_issues(PaintScope::Common),
                                });
                            }
                            XObjectEntry::ImageMetadata { width, height } => {
                                let bbox = transformed_unit_bbox(&state.ctm, page_transform)?;
                                commands.push(DisplayCommand::Image {
                                    image: None,
                                    width,
                                    height,
                                    bbox,
                                    resource_name,
                                    matrix: state.ctm,
                                    page_transform,
                                    fill_alpha: state.fill_alpha.clamp(0.0, 1.0),
                                    clips: state.clips.clone(),
                                    visual_issues: state.visual_issues(PaintScope::Common),
                                });
                            }
                            XObjectEntry::Form(form) => {
                                if depth >= MAX_FORM_XOBJECT_DEPTH {
                                    return Err(DocsightError::ResourceLimit {
                                        resource: "PDF form XObject nesting".to_owned(),
                                        limit: MAX_FORM_XOBJECT_DEPTH as u64,
                                    });
                                }
                                if let Some(reference) = form.reference
                                    && !visited.insert(reference)
                                {
                                    return Err(malformed(
                                        "cycle detected between PDF form XObjects",
                                    ));
                                }
                                let mut nested_state = state.clone();
                                nested_state.ctm = Matrix::new(
                                    form.matrix[0],
                                    form.matrix[1],
                                    form.matrix[2],
                                    form.matrix[3],
                                    form.matrix[4],
                                    form.matrix[5],
                                )
                                .concat(state.ctm);
                                if !nested_state.ctm.is_finite() {
                                    return Err(malformed(
                                        "form XObject matrix produced a non-finite transform",
                                    ));
                                }
                                if nested_state.clips.len() >= MAX_GRAPHICS_DEPTH {
                                    return Err(DocsightError::ResourceLimit {
                                        resource: "PDF clipping path depth".to_owned(),
                                        limit: MAX_GRAPHICS_DEPTH as u64,
                                    });
                                }
                                let bbox_clip =
                                    form_bbox_clip(form.bbox, &nested_state.ctm, page_transform)?;
                                nested_state.clips.push(clip_arena.intern(bbox_clip)?);
                                let mut nested_location = ErrorLocation::default();
                                let nested = parse_content_inner(
                                    &form.content,
                                    page_transform,
                                    &form.resources,
                                    &form.raw_resources,
                                    nested_state,
                                    depth + 1,
                                    visited,
                                    resolve_xobject,
                                    resolver_failed,
                                    clip_arena,
                                    outline_arena,
                                    &mut nested_location,
                                )?;
                                if let Some(reference) = form.reference {
                                    visited.remove(&reference);
                                }
                                operations = operations
                                    .checked_add(nested.operations)
                                    .ok_or_else(operation_limit)?;
                                if operations > MAX_OPERATIONS {
                                    return Err(operation_limit());
                                }
                                let run_base = text_runs.len();
                                commands.extend(nested.commands.into_iter().map(|command| {
                                    match command {
                                        DisplayCommand::Text(index) => {
                                            DisplayCommand::Text(index + run_base)
                                        }
                                        other => other,
                                    }
                                }));
                                for mut run in nested.text_runs {
                                    run.source_offset = token_offset;
                                    run.source_length = 1;
                                    text_runs.push(run);
                                }
                                approximated_font |= nested.approximated_font;
                                total_text_codes =
                                    total_text_codes.saturating_add(nested.total_text_codes);
                                unmapped_text_codes =
                                    unmapped_text_codes.saturating_add(nested.unmapped_text_codes);
                                invisible_text_glyphs = invisible_text_glyphs
                                    .saturating_add(nested.invisible_text_glyphs);
                                visible_non_ws_chars = visible_non_ws_chars
                                    .saturating_add(nested.visible_non_ws_chars);
                                page_visual_issues.extend(nested.page_visual_issues);
                            }
                        }
                    }
                    "gs" => {
                        if operands.len() != 1 {
                            return Err(malformed("gs requires one graphics state name"));
                        }
                        let resource_name = name(&operands[0], &operator)?;
                        let ext_state =
                            ext_graphics_states.get(resource_name).ok_or_else(|| {
                                malformed("gs references an unknown ExtGState resource")
                            })?;
                        state.apply_ext_graphics_state(ext_state)?;
                        if let Some((font, _)) = &ext_state.font {
                            approximated_font |= font.outline.is_none();
                        }
                    }
                    "sh" => {
                        if operands.len() != 1 {
                            return Err(malformed("sh requires one shading name"));
                        }
                        let resource_name = name(&operands[0], &operator)?.to_owned();
                        page_visual_issues.insert(VisualIssue::Shading(resource_name));
                    }
                    "W" | "W*" => {
                        require_empty(&operands, &operator)?;
                        if path.is_empty() {
                            return Err(malformed("clipping operator has no current path"));
                        }
                        state.pending_clip = Some(clip_region_from_path(&path, operator == "W*")?);
                    }
                    _ => {
                        return Err(DocsightError::UnsupportedFeature {
                            feature: format!("PDF content operator {operator}"),
                        });
                    }
                }
                if path.len() > MAX_PATH_SEGMENTS {
                    return Err(DocsightError::ResourceLimit {
                        resource: "PDF path segments".to_owned(),
                        limit: MAX_PATH_SEGMENTS as u64,
                    });
                }
                operands.clear();
            }
        }
    }
    error_location.operator = None;
    error_location.offset = Some(bytes.len() as u64);
    if !operands.is_empty() {
        return Err(malformed("PDF content stream ends with unused operands"));
    }
    if in_text {
        return Err(malformed("unterminated PDF text object"));
    }
    if !stack.is_empty() {
        return Err(malformed("unbalanced PDF graphics state"));
    }
    if marked_content_depth != 0 {
        return Err(malformed("unbalanced PDF marked content"));
    }
    if inline_image {
        return Err(malformed("unterminated PDF inline image"));
    }
    Ok(ParsedContent {
        commands,
        text_runs,
        clip_arena: ClipArena::default(),
        outline_arena: OutlineArena::default(),
        used_xobjects,
        approximated_font,
        total_text_codes,
        unmapped_text_codes,
        invisible_text_glyphs,
        visible_non_ws_chars,
        operations,
        page_visual_issues: page_visual_issues.into_iter().collect(),
    })
}

fn operation_limit() -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "PDF content operations".to_owned(),
        limit: MAX_OPERATIONS as u64,
    }
}

#[allow(clippy::too_many_arguments)]
fn append_text(
    bytes: &[u8],
    state: &mut GraphicsState,
    page_transform: PageTransform,
    anchor_offset: u64,
    anchor_length: u64,
    outline_arena: &mut OutlineArena,
    commands: &mut Vec<DisplayCommand>,
    text_runs: &mut Vec<TextRun>,
    total_text_codes: &mut u64,
    unmapped_text_codes: &mut u64,
    invisible_text_glyphs: &mut u64,
    visible_non_ws_chars: &mut u64,
) -> Result<(), DocsightError> {
    let font = state
        .text
        .font
        .as_ref()
        .ok_or_else(|| malformed("text showing operator used before Tf"))?;
    let decoded = font.decoder.decode(bytes)?;
    *total_text_codes = total_text_codes.saturating_add(decoded.total_codes);
    *unmapped_text_codes = unmapped_text_codes.saturating_add(decoded.unmapped_codes);
    let text = decoded.text;
    if state.text.render_mode == 3 {
        *invisible_text_glyphs = invisible_text_glyphs.saturating_add(decoded.total_codes);
    } else {
        let non_ws = text.chars().filter(|ch| !ch.is_whitespace()).count() as u64;
        *visible_non_ws_chars = visible_non_ws_chars.saturating_add(non_ws);
    }
    let mut glyphs = Vec::new();
    match &font.outline {
        Some(program) if font.cid_identity => {
            program.glyphs_for_identity_into(
                bytes,
                font.cid_to_gid.as_deref().map(Vec::as_slice),
                outline_arena,
                &mut glyphs,
            )?;
        }
        Some(program) => {
            program.glyphs_for_simple_text_into(bytes, &text, outline_arena, &mut glyphs)?;
        }
        None => {}
    }
    if let Some(widths) = &font.simple_widths
        && font.outline.is_some()
    {
        if glyphs.len() != bytes.len() {
            return Err(malformed(
                "simple font outlines disagree with character codes",
            ));
        }
        for (glyph, code) in glyphs.iter_mut().zip(bytes) {
            glyph.advance = widths[usize::from(*code)] * glyph.units_per_em / 1000.0;
        }
    }
    let character_count = text.chars().count() as f32;
    let spaces = if font.cid_widths.is_some() {
        0.0
    } else {
        bytes.iter().filter(|byte| **byte == b' ').count() as f32
    };
    let (advance, code_count) = match &font.cid_widths {
        Some(metrics) => (
            metrics.advance(bytes)? * font.size / 1000.0,
            bytes.len() as f32 / 2.0,
        ),
        None => match &font.simple_widths {
            Some(widths) => (
                bytes
                    .iter()
                    .map(|code| widths[usize::from(*code)])
                    .sum::<f32>()
                    * font.size
                    / 1000.0,
                bytes.len() as f32,
            ),
            None => (character_count * font.size * 0.6, character_count),
        },
    };
    let width = advance + code_count * state.text.char_spacing + spaces * state.text.word_spacing;
    let width = width * state.text.horizontal_scale;
    if text.is_empty() || width.abs() <= f32::EPSILON {
        state.text.matrix = state.text.matrix.translated(width, 0.0);
        return Ok(());
    }
    let combined = state.text.matrix.concat(state.ctm);
    validate_text_matrix(&combined)?;
    let baseline_pdf = combined.transform(0.0, state.text.rise);
    let endpoint_pdf = combined.transform(width, state.text.rise);
    let baseline_pub = page_transform.pdf_to_public(baseline_pdf);
    let text_y0 = state.text.rise - font.size * 0.2;
    let text_y1 = state.text.rise + font.size * 0.8;
    let corners = [
        page_transform.pdf_to_public(combined.transform(0.0, text_y0)),
        page_transform.pdf_to_public(combined.transform(width, text_y0)),
        page_transform.pdf_to_public(combined.transform(0.0, text_y1)),
        page_transform.pdf_to_public(combined.transform(width, text_y1)),
    ];
    let min_x = corners
        .iter()
        .map(|point| point.x)
        .fold(f32::INFINITY, f32::min);
    let min_y = corners
        .iter()
        .map(|point| point.y)
        .fold(f32::INFINITY, f32::min);
    let max_x = corners
        .iter()
        .map(|point| point.x)
        .fold(f32::NEG_INFINITY, f32::max);
    let max_y = corners
        .iter()
        .map(|point| point.y)
        .fold(f32::NEG_INFINITY, f32::max);
    let bbox = Rect::new(min_x, min_y, max_x, max_y).map_err(|_| {
        malformed(format!(
            "text operator at content offset {anchor_offset} produced invalid geometry"
        ))
    })?;
    let alpha = (state.fill_alpha * 255.0).round() as u32;
    let argb = alpha << 24
        | u32::from(state.fill_color.red) << 16
        | u32::from(state.fill_color.green) << 8
        | u32::from(state.fill_color.blue);
    let stroke_alpha = (state.stroke_alpha * 255.0).round() as u32;
    let stroke_argb = stroke_alpha << 24
        | u32::from(state.stroke_color.red) << 16
        | u32::from(state.stroke_color.green) << 8
        | u32::from(state.stroke_color.blue);
    let stroke_scale = state.ctm.stroke_scale()?;
    let stroke_width = state.ctm.stroke_width(state.line_width)?;
    let run = TextRun {
        text,
        bbox,
        baseline_x: baseline_pub.x,
        baseline_y: baseline_pub.y,
        rotation: page_transform.rotation,
        font_size: font.size.abs() * page_transform.user_unit,
        font_name: font.font_name.clone(),
        bold: font.bold,
        argb,
        stroke_argb,
        stroke_style: state.stroke_style(stroke_width, stroke_scale, page_transform.user_unit),
        render_mode: state.text.render_mode,
        mirrored_x: endpoint_pdf.x < baseline_pdf.x,
        source_offset: anchor_offset,
        source_length: anchor_length,
        clips: state.clips.clone(),
        glyphs,
        visual_issues: state.text_visual_issues(font.size),
    };
    let run_index = text_runs.len();
    text_runs.push(run);
    commands.push(DisplayCommand::Text(run_index));
    state.text.matrix = state.text.matrix.translated(width, 0.0);
    Ok(())
}

fn append_rectangle(
    path: &mut Vec<PathSegment>,
    matrix: &Matrix,
    page_transform: PageTransform,
    values: &[f32],
) -> Result<(), DocsightError> {
    let width = values[2];
    let height = values[3];
    if !width.is_finite() || !height.is_finite() || width == 0.0 || height == 0.0 {
        return Err(malformed(
            "rectangle dimensions must be finite and non-zero",
        ));
    }
    let points = [
        matrix.transform(values[0], values[1]),
        matrix.transform(values[0] + width, values[1]),
        matrix.transform(values[0] + width, values[1] + height),
        matrix.transform(values[0], values[1] + height),
    ];
    path.push(PathSegment::Move(public_point(points[0], page_transform)?));
    path.push(PathSegment::Line(public_point(points[1], page_transform)?));
    path.push(PathSegment::Line(public_point(points[2], page_transform)?));
    path.push(PathSegment::Line(public_point(points[3], page_transform)?));
    path.push(PathSegment::Close);
    Ok(())
}

fn public_point(point: Point, page_transform: PageTransform) -> Result<Point, DocsightError> {
    let point = page_transform.pdf_to_public(point);
    if !point.x.is_finite() || !point.y.is_finite() {
        return Err(malformed("graphics operator produced non-finite geometry"));
    }
    Ok(point)
}

fn transformed_unit_bbox(
    matrix: &Matrix,
    page_transform: PageTransform,
) -> Result<Rect, DocsightError> {
    let points = [
        public_point(matrix.transform(0.0, 0.0), page_transform)?,
        public_point(matrix.transform(1.0, 0.0), page_transform)?,
        public_point(matrix.transform(0.0, 1.0), page_transform)?,
        public_point(matrix.transform(1.0, 1.0), page_transform)?,
    ];
    let x0 = points
        .iter()
        .map(|point| point.x)
        .fold(f32::INFINITY, f32::min);
    let y0 = points
        .iter()
        .map(|point| point.y)
        .fold(f32::INFINITY, f32::min);
    let x1 = points
        .iter()
        .map(|point| point.x)
        .fold(f32::NEG_INFINITY, f32::max);
    let y1 = points
        .iter()
        .map(|point| point.y)
        .fold(f32::NEG_INFINITY, f32::max);
    Rect::new(x0, y0, x1, y1).map_err(|_| malformed("XObject transform produced invalid geometry"))
}

fn form_bbox_clip(
    bbox: [f32; 4],
    matrix: &Matrix,
    page_transform: PageTransform,
) -> Result<ClipRegion, DocsightError> {
    let mut polygon = vec![
        public_point(matrix.transform(bbox[0], bbox[1]), page_transform)?,
        public_point(matrix.transform(bbox[2], bbox[1]), page_transform)?,
        public_point(matrix.transform(bbox[2], bbox[3]), page_transform)?,
        public_point(matrix.transform(bbox[0], bbox[3]), page_transform)?,
    ];
    close_polygon(&mut polygon);
    Ok(ClipRegion {
        polygons: vec![polygon],
        even_odd: false,
    })
}

fn validate_text_matrix(matrix: &Matrix) -> Result<(), DocsightError> {
    let values = [matrix.a, matrix.b, matrix.c, matrix.d, matrix.e, matrix.f];
    if values.iter().any(|value| !value.is_finite()) {
        return Err(malformed("text matrix contains non-finite values"));
    }
    if (matrix.a * matrix.d - matrix.b * matrix.c).abs() <= f32::EPSILON {
        return Err(DocsightError::UnsupportedFeature {
            feature: "degenerate PDF text matrix".to_owned(),
        });
    }
    Ok(())
}

fn rgb(red: f32, green: f32, blue: f32) -> Result<Color, DocsightError> {
    let values = [red, green, blue];
    if values
        .iter()
        .any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
    {
        return Err(malformed("color components must be between zero and one"));
    }
    Ok(Color {
        red: (red * 255.0).round() as u8,
        green: (green * 255.0).round() as u8,
        blue: (blue * 255.0).round() as u8,
    })
}

fn cmyk(cyan: f32, magenta: f32, yellow: f32, black: f32) -> Result<Color, DocsightError> {
    let values = [cyan, magenta, yellow, black];
    if values
        .iter()
        .any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
    {
        return Err(malformed("CMYK components must be between zero and one"));
    }
    Ok(Color {
        red: ((1.0 - cyan) * (1.0 - black) * 255.0).round() as u8,
        green: ((1.0 - magenta) * (1.0 - black) * 255.0).round() as u8,
        blue: ((1.0 - yellow) * (1.0 - black) * 255.0).round() as u8,
    })
}

#[derive(Clone, PartialEq)]
enum ColorSpace {
    Gray,
    Rgb,
    Cmyk,
    Pattern,
    Other(String),
}

impl ColorSpace {
    fn parse(name: &str) -> Self {
        match name {
            "DeviceGray" | "G" => Self::Gray,
            "DeviceRGB" | "RGB" => Self::Rgb,
            "DeviceCMYK" | "CMYK" => Self::Cmyk,
            "Pattern" => Self::Pattern,
            _ => Self::Other(name.to_owned()),
        }
    }

    fn color(&self, values: &[f32], operator: &str) -> Result<Color, DocsightError> {
        match (self, values) {
            (Self::Gray, [gray]) => rgb(*gray, *gray, *gray),
            (Self::Rgb, [red, green, blue]) => rgb(*red, *green, *blue),
            (Self::Cmyk, [cyan, magenta, yellow, black]) => cmyk(*cyan, *magenta, *yellow, *black),
            (Self::Other(_), values) if values.iter().all(|value| value.is_finite()) => Ok(Color {
                red: 0,
                green: 0,
                blue: 0,
            }),
            _ => Err(malformed(format!(
                "{operator} component count does not match the active color space"
            ))),
        }
    }
}

fn line_cap(value: f32) -> Result<LineCap, DocsightError> {
    match value as u8 {
        0 => Ok(LineCap::Butt),
        1 => Ok(LineCap::Round),
        2 => Ok(LineCap::Square),
        _ => Err(malformed("line cap must be 0, 1, or 2")),
    }
}

fn line_join(value: f32) -> Result<LineJoin, DocsightError> {
    match value as u8 {
        0 => Ok(LineJoin::Miter),
        1 => Ok(LineJoin::Round),
        2 => Ok(LineJoin::Bevel),
        _ => Err(malformed("line join must be 0, 1, or 2")),
    }
}

fn validate_dash_pattern(dash: &[f32]) -> Result<(), DocsightError> {
    if dash.iter().any(|value| !value.is_finite() || *value < 0.0) {
        return Err(malformed(
            "dash array values must be finite and non-negative",
        ));
    }
    if !dash.is_empty() && dash.iter().all(|value| *value == 0.0) {
        return Err(malformed("dash array cannot contain only zero lengths"));
    }
    Ok(())
}

fn validate_rendering_intent(intent: &str) -> Result<(), DocsightError> {
    match intent {
        "AbsoluteColorimetric" | "RelativeColorimetric" | "Saturation" | "Perceptual" => Ok(()),
        _ => Err(malformed("ri references an invalid rendering intent")),
    }
}

fn require_text(in_text: bool, operator: &str) -> Result<(), DocsightError> {
    if in_text {
        Ok(())
    } else {
        Err(malformed(format!("{operator} used outside a text object")))
    }
}

fn require_empty(operands: &[ContentValue], operator: &str) -> Result<(), DocsightError> {
    if operands.is_empty() {
        Ok(())
    } else {
        Err(malformed(format!("{operator} does not accept operands")))
    }
}

fn require_open_subpath(path: &[PathSegment], operator: &str) -> Result<(), DocsightError> {
    let open = path.iter().rev().find_map(|segment| match segment {
        PathSegment::Move(_) => Some(true),
        PathSegment::Close => Some(false),
        _ => None,
    });
    if open == Some(true) {
        Ok(())
    } else {
        Err(malformed(format!(
            "{operator} requires an open current subpath"
        )))
    }
}

fn current_path_point(path: &[PathSegment]) -> Result<Point, DocsightError> {
    path.iter()
        .rev()
        .find_map(|segment| match segment {
            PathSegment::Move(point) | PathSegment::Line(point) => Some(*point),
            PathSegment::Cubic(_, _, point) => Some(*point),
            PathSegment::Close => None,
        })
        .ok_or_else(|| malformed("curve operator has no current point"))
}

fn numbers(
    operands: &[ContentValue],
    expected: usize,
    operator: &str,
) -> Result<Vec<f32>, DocsightError> {
    if operands.len() != expected {
        return Err(malformed(format!(
            "{operator} requires {expected} numeric operands"
        )));
    }
    operands
        .iter()
        .map(|value| number(value, operator))
        .collect()
}

fn number(value: &ContentValue, operator: &str) -> Result<f32, DocsightError> {
    match value {
        ContentValue::Number(value) if value.is_finite() => Ok(*value),
        _ => Err(malformed(format!("{operator} requires numeric operands"))),
    }
}

fn name<'a>(value: &'a ContentValue, operator: &str) -> Result<&'a str, DocsightError> {
    match value {
        ContentValue::Name(value) => Ok(value),
        _ => Err(malformed(format!("{operator} requires a name operand"))),
    }
}

fn string_operand<'a>(
    operands: &'a [ContentValue],
    operator: &str,
) -> Result<&'a [u8], DocsightError> {
    if operands.len() != 1 {
        return Err(malformed(format!("{operator} requires one string operand")));
    }
    match &operands[0] {
        ContentValue::String(value) => Ok(value),
        _ => Err(malformed(format!("{operator} requires a string operand"))),
    }
}

fn array_operand<'a>(
    operands: &'a [ContentValue],
    operator: &str,
) -> Result<&'a [ContentValue], DocsightError> {
    if operands.len() != 1 {
        return Err(malformed(format!("{operator} requires one array operand")));
    }
    match &operands[0] {
        ContentValue::Array(value) => Ok(value),
        _ => Err(malformed(format!("{operator} requires an array operand"))),
    }
}

fn validate_inline_image_dictionary(operands: &[ContentValue]) -> Result<(), DocsightError> {
    if operands.is_empty() || !operands.len().is_multiple_of(2) {
        return Err(malformed(
            "inline PDF image dictionary requires key-value pairs",
        ));
    }
    for pair in operands.chunks_exact(2) {
        if !matches!(pair[0], ContentValue::Name(_)) {
            return Err(malformed("inline PDF image dictionary keys must be names"));
        }
    }
    Ok(())
}

#[derive(Clone)]
struct GraphicsState {
    ctm: Matrix,
    fill_color: Color,
    stroke_color: Color,
    fill_color_space: ColorSpace,
    stroke_color_space: ColorSpace,
    fill_alpha: f32,
    stroke_alpha: f32,
    line_width: f32,
    line_cap: LineCap,
    line_join: LineJoin,
    miter_limit: f32,
    dash: Vec<f32>,
    dash_phase: f32,
    text: TextState,
    clips: ClipStack,
    pending_clip: Option<ClipRegion>,
    fill_pattern: Option<String>,
    stroke_pattern: Option<String>,
    ignored_ext_keys: BTreeSet<String>,
    blend_modes: Vec<String>,
    soft_mask: bool,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            ctm: Matrix::identity(),
            fill_color: Color {
                red: 0,
                green: 0,
                blue: 0,
            },
            stroke_color: Color {
                red: 0,
                green: 0,
                blue: 0,
            },
            fill_color_space: ColorSpace::Gray,
            stroke_color_space: ColorSpace::Gray,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            line_width: 1.0,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            miter_limit: 10.0,
            dash: Vec::new(),
            dash_phase: 0.0,
            text: TextState::default(),
            clips: ClipStack::new(),
            pending_clip: None,
            fill_pattern: None,
            stroke_pattern: None,
            ignored_ext_keys: BTreeSet::new(),
            blend_modes: Vec::new(),
            soft_mask: false,
        }
    }
}

impl GraphicsState {
    fn visual_issues(&self, scope: PaintScope) -> Vec<VisualIssue> {
        let mut issues = self
            .ignored_ext_keys
            .iter()
            .cloned()
            .map(VisualIssue::ExtGraphicsState)
            .collect::<BTreeSet<_>>();
        if self.soft_mask {
            issues.insert(VisualIssue::SoftMask);
        }
        issues.extend(self.blend_modes.iter().cloned().map(VisualIssue::BlendMode));
        if matches!(scope, PaintScope::Fill) {
            if let ColorSpace::Other(name) = &self.fill_color_space {
                issues.insert(VisualIssue::ColorSpace(name.clone()));
            }
            if let Some(pattern) = &self.fill_pattern {
                issues.insert(VisualIssue::Pattern(pattern.clone()));
            }
        }
        if matches!(scope, PaintScope::Stroke) {
            if let ColorSpace::Other(name) = &self.stroke_color_space {
                issues.insert(VisualIssue::ColorSpace(name.clone()));
            }
            if let Some(pattern) = &self.stroke_pattern {
                issues.insert(VisualIssue::Pattern(pattern.clone()));
            }
            if self.ctm.has_non_uniform_scale() {
                issues.insert(VisualIssue::NonUniformStroke);
            }
        }
        issues.into_iter().collect()
    }

    fn text_visual_issues(&self, font_size: f32) -> Vec<VisualIssue> {
        let paints_fill = matches!(self.text.render_mode, 0 | 2 | 4 | 6);
        let paints_stroke = matches!(self.text.render_mode, 1 | 2 | 5 | 6);
        let mut issues = if paints_fill || paints_stroke {
            self.visual_issues(PaintScope::Common)
        } else {
            Vec::new()
        };
        if paints_fill {
            issues.extend(self.visual_issues(PaintScope::Fill));
        }
        if paints_stroke {
            issues.extend(self.visual_issues(PaintScope::Stroke));
        }
        if self.text.render_mode >= 4 {
            issues.push(VisualIssue::TextClip);
        }
        if font_size.is_sign_negative() && self.text.render_mode != 3 {
            issues.push(VisualIssue::NegativeFontSize);
        }
        issues.sort();
        issues.dedup();
        issues
    }

    fn fill_paint(&self) -> Paint {
        Paint {
            color: self.fill_color,
            alpha: self.fill_alpha,
        }
    }

    fn stroke_paint(&self) -> Paint {
        Paint {
            color: self.stroke_color,
            alpha: self.stroke_alpha,
        }
    }

    fn stroke_style(&self, width: f32, scale: f32, user_unit: f32) -> StrokeStyle {
        StrokeStyle {
            width: width * user_unit,
            cap: self.line_cap,
            join: self.line_join,
            miter_limit: self.miter_limit,
            dash: self
                .dash
                .iter()
                .map(|value| value * scale * user_unit)
                .collect(),
            dash_phase: self.dash_phase * scale * user_unit,
        }
    }

    fn apply_ext_graphics_state(&mut self, state: &ExtGraphicsState) -> Result<(), DocsightError> {
        if let Some(alpha) = state.fill_alpha {
            self.fill_alpha = alpha;
        }
        if let Some(alpha) = state.stroke_alpha {
            self.stroke_alpha = alpha;
        }
        if let Some(width) = state.line_width {
            self.line_width = width;
        }
        if let Some(cap) = state.line_cap {
            self.line_cap = cap;
        }
        if let Some(join) = state.line_join {
            self.line_join = join;
        }
        if let Some(limit) = state.miter_limit {
            self.miter_limit = limit;
        }
        if let Some((dash, phase)) = &state.dash {
            self.dash.clone_from(dash);
            self.dash_phase = *phase;
        }
        if let Some((font, size)) = &state.font {
            self.text.font = Some(FontSelection {
                size: *size,
                bold: font.bold,
                font_name: font.base_font.clone(),
                decoder: font.decoder.clone(),
                cid_widths: font.cid_widths.clone(),
                simple_widths: font.simple_widths,
                outline: font.outline.clone(),
                cid_identity: font.cid_identity,
                cid_to_gid: font.cid_to_gid.clone(),
            });
        }
        if !state.ignored_keys.is_empty() {
            self.ignored_ext_keys
                .extend(state.ignored_keys.iter().cloned());
        }
        if let Some(blend_modes) = &state.blend_modes {
            self.blend_modes.clone_from(blend_modes);
        }
        if let Some(soft_mask) = state.soft_mask {
            self.soft_mask = soft_mask;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum PaintScope {
    Common,
    Fill,
    Stroke,
}

#[derive(Clone)]
struct TextState {
    matrix: Matrix,
    line_matrix: Matrix,
    font: Option<FontSelection>,
    leading: f32,
    char_spacing: f32,
    word_spacing: f32,
    horizontal_scale: f32,
    rise: f32,
    render_mode: u8,
}

impl Default for TextState {
    fn default() -> Self {
        Self {
            matrix: Matrix::identity(),
            line_matrix: Matrix::identity(),
            font: None,
            leading: 0.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            horizontal_scale: 1.0,
            rise: 0.0,
            render_mode: 0,
        }
    }
}

#[derive(Clone)]
struct FontSelection {
    size: f32,
    bold: bool,
    font_name: String,
    decoder: FontDecoder,
    cid_widths: Option<CidWidths>,
    simple_widths: Option<[f32; 256]>,
    outline: Option<Rc<FontProgram>>,
    cid_identity: bool,
    cid_to_gid: Option<Rc<Vec<u16>>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Matrix {
    pub(crate) a: f32,
    pub(crate) b: f32,
    pub(crate) c: f32,
    pub(crate) d: f32,
    pub(crate) e: f32,
    pub(crate) f: f32,
}

fn commit_pending_clip(
    state: &mut GraphicsState,
    clip_arena: &mut ClipArena,
) -> Result<(), DocsightError> {
    if let Some(clip) = state.pending_clip.take() {
        if state.clips.len() >= MAX_GRAPHICS_DEPTH {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF clipping path depth".to_owned(),
                limit: MAX_GRAPHICS_DEPTH as u64,
            });
        }
        state.clips.push(clip_arena.intern(clip)?);
    }
    Ok(())
}

fn clip_region_from_path(
    path: &[PathSegment],
    even_odd: bool,
) -> Result<ClipRegion, DocsightError> {
    let polygons = flatten_clip_path(path)?
        .into_iter()
        .filter(|polygon| polygon.len() >= 3)
        .collect::<Vec<_>>();
    Ok(ClipRegion { polygons, even_odd })
}

fn flatten_clip_path(path: &[PathSegment]) -> Result<Vec<Vec<Point>>, DocsightError> {
    let mut result = Vec::new();
    let mut current = Vec::new();
    let mut cursor = None;
    for segment in path {
        match segment {
            PathSegment::Move(point) => {
                if !current.is_empty() {
                    close_polygon(&mut current);
                    result.push(std::mem::take(&mut current));
                }
                current.push(*point);
                cursor = Some(*point);
            }
            PathSegment::Line(point) => {
                if cursor.is_none() {
                    return Err(malformed("clipping line has no starting point"));
                }
                current.push(*point);
                cursor = Some(*point);
            }
            PathSegment::Cubic(first, second, end) => {
                let start =
                    cursor.ok_or_else(|| malformed("clipping curve has no starting point"))?;
                flatten_clip_cubic(start, *first, *second, *end, 0, &mut current)?;
                cursor = Some(*end);
            }
            PathSegment::Close => {
                close_polygon(&mut current);
            }
        }
    }
    if !current.is_empty() {
        close_polygon(&mut current);
        result.push(current);
    }
    Ok(result)
}

fn flatten_clip_cubic(
    start: Point,
    first: Point,
    second: Point,
    end: Point,
    depth: u8,
    output: &mut Vec<Point>,
) -> Result<(), DocsightError> {
    if output.len() >= MAX_PATH_SEGMENTS {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF clipping path segments".to_owned(),
            limit: MAX_PATH_SEGMENTS as u64,
        });
    }
    if depth >= 12 || clip_cubic_flatness(start, first, second, end) <= 0.01 {
        output.push(end);
        return Ok(());
    }
    let start_first = point_midpoint(start, first);
    let first_second = point_midpoint(first, second);
    let second_end = point_midpoint(second, end);
    let left_second = point_midpoint(start_first, first_second);
    let right_first = point_midpoint(first_second, second_end);
    let middle = point_midpoint(left_second, right_first);
    flatten_clip_cubic(start, start_first, left_second, middle, depth + 1, output)?;
    flatten_clip_cubic(middle, right_first, second_end, end, depth + 1, output)
}

fn clip_cubic_flatness(start: Point, first: Point, second: Point, end: Point) -> f32 {
    clip_point_line_distance(first, start, end).max(clip_point_line_distance(second, start, end))
}

fn clip_point_line_distance(point: Point, start: Point, end: Point) -> f32 {
    let dx = end.x - start.x;
    let dy = end.y - start.y;
    let length = (dx * dx + dy * dy).sqrt();
    if length <= f32::EPSILON {
        ((point.x - start.x).powi(2) + (point.y - start.y).powi(2)).sqrt()
    } else {
        (dx * (point.y - start.y) - dy * (point.x - start.x)).abs() / length
    }
}

fn point_midpoint(first: Point, second: Point) -> Point {
    Point {
        x: (first.x + second.x) / 2.0,
        y: (first.y + second.y) / 2.0,
    }
}

fn close_polygon(polygon: &mut Vec<Point>) {
    if let Some(first) = polygon.first().copied()
        && polygon.last().copied() != Some(first)
    {
        polygon.push(first);
    }
}

impl Matrix {
    fn identity() -> Self {
        Self::new(1.0, 0.0, 0.0, 1.0, 0.0, 0.0)
    }

    fn new(a: f32, b: f32, c: f32, d: f32, e: f32, f: f32) -> Self {
        Self { a, b, c, d, e, f }
    }

    fn transform(self, x: f32, y: f32) -> Point {
        Point {
            x: x * self.a + y * self.c + self.e,
            y: x * self.b + y * self.d + self.f,
        }
    }

    fn concat(self, other: Self) -> Self {
        Self {
            a: self.a * other.a + self.b * other.c,
            b: self.a * other.b + self.b * other.d,
            c: self.c * other.a + self.d * other.c,
            d: self.c * other.b + self.d * other.d,
            e: self.e * other.a + self.f * other.c + other.e,
            f: self.e * other.b + self.f * other.d + other.f,
        }
    }

    fn translated(self, x: f32, y: f32) -> Self {
        Self {
            e: self.e + x * self.a + y * self.c,
            f: self.f + x * self.b + y * self.d,
            ..self
        }
    }

    fn is_finite(self) -> bool {
        [self.a, self.b, self.c, self.d, self.e, self.f]
            .iter()
            .all(|value| value.is_finite())
    }

    fn stroke_width(self, width: f32) -> Result<f32, DocsightError> {
        let transformed = width * self.stroke_scale()?;
        if !transformed.is_finite() || transformed < 0.0 {
            return Err(malformed("stroke transform produced an invalid width"));
        }
        Ok(transformed)
    }

    fn has_non_uniform_scale(self) -> bool {
        let horizontal = (self.a * self.a + self.b * self.b).sqrt();
        let vertical = (self.c * self.c + self.d * self.d).sqrt();
        horizontal.is_finite() && vertical.is_finite() && (horizontal - vertical).abs() > 0.0001
    }

    fn stroke_scale(self) -> Result<f32, DocsightError> {
        let horizontal = (self.a * self.a + self.b * self.b).sqrt();
        let vertical = (self.c * self.c + self.d * self.d).sqrt();
        if !horizontal.is_finite() || !vertical.is_finite() {
            return Err(malformed("stroke transform produced a non-finite width"));
        }
        if (horizontal - vertical).abs() > 0.0001 {
            let mean = (horizontal * vertical).sqrt();
            if !mean.is_finite() || mean < 0.0 {
                return Err(malformed("stroke transform produced a non-finite width"));
            }
            return Ok(mean);
        }
        Ok(horizontal)
    }
}

#[derive(Clone, Debug)]
enum ContentValue {
    Number(f32),
    Name(String),
    String(Vec<u8>),
    Array(Vec<ContentValue>),
    Dictionary,
}

enum ContentToken {
    Operand(ContentValue),
    Operator(String, usize, usize),
}

struct ContentLexer<'a> {
    bytes: &'a [u8],
    cursor: usize,
}

impl<'a> ContentLexer<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, cursor: 0 }
    }

    fn next_token(&mut self) -> Result<Option<ContentToken>, DocsightError> {
        self.skip_space_and_comments();
        let byte = match self.peek() {
            Some(byte) => byte,
            None => return Ok(None),
        };
        let token = match byte {
            b'/' => ContentToken::Operand(ContentValue::Name(self.parse_name()?)),
            b'(' => ContentToken::Operand(ContentValue::String(self.parse_string()?)),
            b'<' if self.bytes.get(self.cursor + 1) != Some(&b'<') => {
                ContentToken::Operand(ContentValue::String(self.parse_hex_string()?))
            }
            b'<' => ContentToken::Operand(self.parse_dictionary()?),
            b'[' => ContentToken::Operand(ContentValue::Array(self.parse_array()?)),
            b'+' | b'-' | b'.' | b'0'..=b'9' => {
                ContentToken::Operand(ContentValue::Number(self.parse_number()?))
            }
            _ => {
                let start = self.cursor;
                let operator = self.parse_operator()?;
                let end = self.cursor;
                ContentToken::Operator(operator, start, end)
            }
        };
        Ok(Some(token))
    }

    fn parse_array(&mut self) -> Result<Vec<ContentValue>, DocsightError> {
        self.cursor += 1;
        let mut values = Vec::new();
        loop {
            self.skip_space_and_comments();
            match self.peek() {
                Some(b']') => {
                    self.cursor += 1;
                    return Ok(values);
                }
                Some(b'(') => values.push(ContentValue::String(self.parse_string()?)),
                Some(b'<') if self.bytes.get(self.cursor + 1) != Some(&b'<') => {
                    values.push(ContentValue::String(self.parse_hex_string()?));
                }
                Some(b'<') => values.push(self.parse_dictionary()?),
                Some(b'/') => values.push(ContentValue::Name(self.parse_name()?)),
                Some(b'+' | b'-' | b'.' | b'0'..=b'9') => {
                    values.push(ContentValue::Number(self.parse_number()?));
                }
                Some(_) => return Err(malformed("invalid PDF content array item")),
                None => return Err(malformed("unterminated PDF content array")),
            }
        }
    }

    fn parse_dictionary(&mut self) -> Result<ContentValue, DocsightError> {
        if self.bytes.get(self.cursor..self.cursor + 2) != Some(b"<<") {
            return Err(malformed("invalid inline PDF dictionary"));
        }
        self.cursor += 2;
        let mut depth = 1usize;
        while self.cursor < self.bytes.len() {
            self.skip_space_and_comments();
            if self.cursor >= self.bytes.len() {
                break;
            }
            if self.bytes.get(self.cursor..self.cursor + 2) == Some(b"<<") {
                depth = depth
                    .checked_add(1)
                    .ok_or_else(|| malformed("PDF dictionary depth overflow"))?;
                if depth > MAX_STRING_DEPTH {
                    return Err(DocsightError::ResourceLimit {
                        resource: "PDF inline dictionary depth".to_owned(),
                        limit: MAX_STRING_DEPTH as u64,
                    });
                }
                self.cursor += 2;
            } else if self.bytes.get(self.cursor..self.cursor + 2) == Some(b">>") {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| malformed("unbalanced inline PDF dictionary"))?;
                self.cursor += 2;
                if depth == 0 {
                    return Ok(ContentValue::Dictionary);
                }
            } else {
                match self.peek() {
                    Some(b'(') => {
                        self.parse_string()?;
                    }
                    Some(b'<') => {
                        self.parse_hex_string()?;
                    }
                    _ => self.cursor += 1,
                }
            }
        }
        Err(malformed("unterminated inline PDF dictionary"))
    }

    fn parse_string(&mut self) -> Result<Vec<u8>, DocsightError> {
        self.cursor += 1;
        let mut result = Vec::new();
        let mut depth = 1usize;
        while let Some(byte) = self.take() {
            match byte {
                b'(' => {
                    if depth >= MAX_STRING_DEPTH {
                        return Err(DocsightError::ResourceLimit {
                            resource: "PDF content string nesting".to_owned(),
                            limit: MAX_STRING_DEPTH as u64,
                        });
                    }
                    depth += 1;
                    result.push(byte);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(result);
                    }
                    result.push(byte);
                }
                b'\\' => parse_content_escape(self, &mut result)?,
                _ => result.push(byte),
            }
        }
        Err(malformed("unterminated PDF content string"))
    }

    fn parse_hex_string(&mut self) -> Result<Vec<u8>, DocsightError> {
        self.cursor += 1;
        let mut nibbles = Vec::new();
        loop {
            let byte = self
                .take()
                .ok_or_else(|| malformed("unterminated PDF content hex string"))?;
            match byte {
                b'>' => break,
                byte if is_space(byte) => {}
                _ => nibbles.push(hex_digit(byte)?),
            }
        }
        let mut result = Vec::with_capacity(nibbles.len().div_ceil(2));
        let mut pairs = nibbles.chunks_exact(2);
        for pair in &mut pairs {
            result.push(pair[0] << 4 | pair[1]);
        }
        if let [high] = pairs.remainder() {
            result.push(high << 4);
        }
        Ok(result)
    }

    fn parse_name(&mut self) -> Result<String, DocsightError> {
        self.cursor += 1;
        let mut bytes = Vec::new();
        while self.peek().is_some_and(|byte| !is_delimiter(byte)) {
            let byte = self.take().ok_or_else(|| malformed("truncated PDF name"))?;
            if byte == b'#' {
                let high = self
                    .take()
                    .ok_or_else(|| malformed("truncated PDF name escape"))?;
                let low = self
                    .take()
                    .ok_or_else(|| malformed("truncated PDF name escape"))?;
                bytes.push(hex_digit(high)? << 4 | hex_digit(low)?);
            } else {
                bytes.push(byte);
            }
        }
        if bytes.is_empty() {
            return Err(malformed("empty PDF content name"));
        }
        String::from_utf8(bytes).map_err(|_| malformed("PDF content name is not UTF-8"))
    }

    fn parse_number(&mut self) -> Result<f32, DocsightError> {
        let start = self.cursor;
        while self
            .peek()
            .is_some_and(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.'))
        {
            self.cursor += 1;
        }
        let text = std::str::from_utf8(&self.bytes[start..self.cursor])
            .map_err(|_| malformed("PDF content number is not ASCII"))?;
        let value = text
            .parse::<f32>()
            .map_err(|_| malformed("invalid PDF content number"))?;
        if !value.is_finite() {
            return Err(malformed("non-finite PDF content number"));
        }
        Ok(value)
    }

    fn parse_operator(&mut self) -> Result<String, DocsightError> {
        let start = self.cursor;
        while self.peek().is_some_and(|byte| !is_delimiter(byte)) {
            self.cursor += 1;
        }
        if self.cursor == start {
            return Err(malformed(format!(
                "invalid PDF content token at byte {start} (0x{:02x})",
                self.bytes[start]
            )));
        }
        String::from_utf8(self.bytes[start..self.cursor].to_vec())
            .map_err(|_| malformed("PDF content operator is not ASCII"))
    }

    fn skip_space_and_comments(&mut self) {
        loop {
            while self.peek().is_some_and(is_space) {
                self.cursor += 1;
            }
            if self.peek() != Some(b'%') {
                break;
            }
            while let Some(byte) = self.take() {
                if byte == b'\r' || byte == b'\n' {
                    break;
                }
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.cursor).copied()
    }

    fn take(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.cursor += 1;
        Some(byte)
    }
}

fn parse_content_escape(
    lexer: &mut ContentLexer<'_>,
    result: &mut Vec<u8>,
) -> Result<(), DocsightError> {
    let byte = lexer
        .take()
        .ok_or_else(|| malformed("truncated PDF content string escape"))?;
    match byte {
        b'n' => result.push(b'\n'),
        b'r' => result.push(b'\r'),
        b't' => result.push(b'\t'),
        b'b' => result.push(8),
        b'f' => result.push(12),
        b'(' | b')' | b'\\' => result.push(byte),
        b'\r' => {
            if lexer.peek() == Some(b'\n') {
                lexer.cursor += 1;
            }
        }
        b'\n' => {}
        b'0'..=b'7' => {
            let mut value = u16::from(byte - b'0');
            for _ in 0..2 {
                match lexer.peek() {
                    Some(next @ b'0'..=b'7') => {
                        lexer.cursor += 1;
                        value = value * 8 + u16::from(next - b'0');
                    }
                    _ => break,
                }
            }
            result.push(u8::try_from(value).map_err(|_| malformed("invalid octal escape"))?);
        }
        _ => result.push(byte),
    }
    Ok(())
}

fn is_space(byte: u8) -> bool {
    matches!(byte, 0 | 9 | 10 | 12 | 13 | 32)
}

fn is_delimiter(byte: u8) -> bool {
    is_space(byte)
        || matches!(
            byte,
            b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
        )
}

pub(crate) fn fonts_from_resources(
    resources: &BTreeMap<String, Value>,
    resolve: impl Fn(&Value) -> Result<Value, DocsightError>,
    decode_stream_value: impl Fn(&Value) -> Result<Vec<u8>, DocsightError>,
    font_cache: &FontCache,
) -> Result<BTreeMap<String, Rc<FontInfo>>, DocsightError> {
    let font_value = match resources.get("Font") {
        Some(value) => resolve(value)?,
        None => return Ok(BTreeMap::new()),
    };
    let font_dict = match font_value {
        Value::Dict(dict) => dict,
        _ => return Err(malformed("Font resource must be a dictionary")),
    };
    let mut fonts = BTreeMap::new();
    for (resource_name, value) in font_dict {
        let reference = match value {
            Value::Ref(reference) => Some(reference),
            _ => None,
        };
        if let Some(reference) = reference
            && let Some(font) = font_cache.get_by_reference(reference)
        {
            fonts.insert(resource_name, font);
            continue;
        }
        let value = resolve(&value)?;
        let dict = match value {
            Value::Dict(dict) => dict,
            _ => return Err(malformed("font resource must resolve to a dictionary")),
        };
        let subtype = dict
            .get("Subtype")
            .ok_or_else(|| malformed("font has no Subtype"))?;
        let subtype = match subtype {
            Value::Name(value) => value.as_str(),
            _ => return Err(malformed("font Subtype must be a name")),
        };
        if !matches!(subtype, "Type0" | "Type1" | "TrueType" | "Type3") {
            return Err(DocsightError::UnsupportedFeature {
                feature: "PDF fonts other than Type0, Type1, Type3, or TrueType".to_owned(),
            });
        }
        let descendant = if subtype == "Type0" {
            let descendants = match dict.get("DescendantFonts") {
                Some(value) => resolve(value)?,
                None => return Err(malformed("Type0 font has no DescendantFonts")),
            };
            let descendants = match descendants {
                Value::Array(values) if !values.is_empty() => values,
                _ => return Err(malformed("Type0 DescendantFonts must be a non-empty array")),
            };
            let descendant = resolve(&descendants[0])?;
            let descendant = match descendant {
                Value::Dict(dict) => dict,
                _ => {
                    return Err(malformed(
                        "Type0 descendant font must resolve to a dictionary",
                    ));
                }
            };
            let descendant_subtype = match descendant.get("Subtype") {
                Some(Value::Name(value)) => value.as_str(),
                _ => return Err(malformed("Type0 descendant has no valid Subtype")),
            };
            if !matches!(descendant_subtype, "CIDFontType0" | "CIDFontType2") {
                return Err(DocsightError::UnsupportedFeature {
                    feature: format!("PDF Type0 descendant font {descendant_subtype}"),
                });
            }
            Some(descendant)
        } else {
            None
        };
        let base_font = match dict
            .get("BaseFont")
            .or_else(|| descendant.as_ref().and_then(|dict| dict.get("BaseFont")))
        {
            Some(Value::Name(value)) => value.as_str(),
            Some(_) => {
                return Err(malformed("BaseFont must be a name"));
            }
            None if subtype == "Type3" => resource_name.as_str(),
            None => {
                return Err(malformed("font has no BaseFont"));
            }
        };
        let canonical_font = canonical_base_font(base_font).to_owned();
        let bold = match canonical_font.as_str() {
            "Helvetica" | "Helvetica-Oblique" | "Times-Roman" | "Times-Italic" | "Courier"
            | "Courier-Oblique" | "Symbol" | "ZapfDingbats" => false,
            "Helvetica-Bold"
            | "Helvetica-BoldOblique"
            | "Times-Bold"
            | "Times-BoldItalic"
            | "Courier-Bold"
            | "Courier-BoldOblique" => true,
            _ if matches!(subtype, "Type0" | "Type1" | "Type3" | "TrueType") => {
                canonical_font.contains("Bold")
            }
            _ => {
                return Err(DocsightError::UnsupportedFeature {
                    feature: format!("PDF base font {base_font}"),
                });
            }
        };
        let descriptor_value = dict.get("FontDescriptor").or_else(|| {
            descendant
                .as_ref()
                .and_then(|descendant| descendant.get("FontDescriptor"))
        });
        let encoding = match dict.get("Encoding") {
            Some(value) => Some(resolve(value)?),
            None => None,
        };
        let mut simple_widths = None;
        let mut outline = None;
        if let Some(value) = descriptor_value {
            let Value::Dict(descriptor) = resolve(value)? else {
                return Err(malformed("FontDescriptor must resolve to a dictionary"));
            };
            if descendant.is_none() {
                simple_widths = parse_simple_widths(&dict, &descriptor, &resolve)?;
            }
            let files: Vec<_> = ["FontFile", "FontFile2", "FontFile3"]
                .into_iter()
                .filter_map(|key| descriptor.get(key).map(|value| (key, value)))
                .collect();
            if files.len() > 1 {
                return Err(malformed(
                    "FontDescriptor declares multiple embedded font programs",
                ));
            }
            if let Some((kind, value)) = files.first() {
                let data = decode_stream_value(value)?;
                let max_font_bytes = font_cache.max_font_bytes();
                let program = match *kind {
                    "FontFile2" => FontProgram::parse_with_limit(data, max_font_bytes)?,
                    "FontFile" => FontProgram::postscript_with_limit(
                        data,
                        false,
                        encoding.as_ref(),
                        simple_widths,
                        max_font_bytes,
                    )?,
                    "FontFile3" => {
                        let Value::Stream(stream) = resolve(value)? else {
                            return Err(malformed("FontFile3 must be a stream"));
                        };
                        match stream.dict.get("Subtype") {
                            Some(Value::Name(name))
                                if matches!(name.as_str(), "Type1C" | "CIDFontType0C") =>
                            {
                                FontProgram::postscript_with_limit(
                                    data,
                                    true,
                                    encoding.as_ref(),
                                    simple_widths,
                                    max_font_bytes,
                                )?
                            }
                            _ => return Err(DocsightError::UnsupportedFeature {
                                feature:
                                    "embedded FontFile3 format other than Type1C or CIDFontType0C"
                                        .to_owned(),
                            }),
                        }
                    }
                    _ => return Err(malformed("unknown embedded font program kind")),
                };
                outline = Some(Rc::new(program));
            }
        }
        let decoder = match dict.get("ToUnicode").or_else(|| {
            descendant
                .as_ref()
                .and_then(|descendant| descendant.get("ToUnicode"))
        }) {
            Some(value) => FontDecoder::ToUnicode(parse_to_unicode(&decode_stream_value(value)?)?),
            None if subtype == "Type0" => match &outline {
                Some(program) if program.has_glyph_unicode() => {
                    FontDecoder::GlyphIdentity(Rc::clone(program))
                }
                _ => {
                    return Err(DocsightError::UnsupportedFeature {
                        feature: "Type0 PDF font without ToUnicode CMap".to_owned(),
                    });
                }
            },
            None if subtype == "TrueType" && !dict.contains_key("Encoding") => {
                return Err(DocsightError::UnsupportedFeature {
                    feature: "TrueType PDF font without ToUnicode or an explicit encoding"
                        .to_owned(),
                });
            }
            None if subtype == "Type3" && !dict.contains_key("Encoding") => {
                return Err(DocsightError::UnsupportedFeature {
                    feature: "Type3 PDF font without ToUnicode or an explicit encoding".to_owned(),
                });
            }
            None => match &outline {
                Some(program) if program.intrinsic_characters().is_some() => {
                    FontDecoder::Simple(Rc::new(SimpleEncoding {
                        characters: program
                            .intrinsic_characters()
                            .ok_or_else(|| malformed("PostScript encoding is unavailable"))?,
                    }))
                }
                _ => decoder_from_encoding(encoding.as_ref())?,
            },
        };
        let mut cid_to_gid = None;
        let cid_identity = match &descendant {
            Some(descendant) => {
                if !matches!(encoding.as_ref(), Some(Value::Name(name)) if name == "Identity-H") {
                    return Err(DocsightError::UnsupportedFeature {
                        feature: "CID metrics require Identity-H font encoding".to_owned(),
                    });
                }
                cid_to_gid = match descendant.get("CIDToGIDMap") {
                    None => None,
                    Some(Value::Name(name)) if name == "Identity" => None,
                    Some(value) => {
                        let table = decode_stream_value(value)?;
                        if !table.len().is_multiple_of(2) {
                            return Err(malformed(
                                "CIDToGIDMap stream must hold two bytes per CID",
                            ));
                        }
                        if table.len() / 2 > MAX_CID_TO_GID_ENTRIES {
                            return Err(DocsightError::ResourceLimit {
                                resource: "PDF CIDToGIDMap entries".to_owned(),
                                limit: MAX_CID_TO_GID_ENTRIES as u64,
                            });
                        }
                        Some(Rc::new(
                            table
                                .chunks_exact(2)
                                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                                .collect::<Vec<u16>>(),
                        ))
                    }
                };
                true
            }
            None => false,
        };
        let cid_widths = match &descendant {
            Some(descendant) => Some(CidWidths::parse(descendant, &resolve)?),
            None => None,
        };
        let font = Rc::new(FontInfo {
            bold,
            base_font: canonical_font.clone(),
            decoder,
            cid_widths,
            simple_widths,
            outline,
            cid_identity,
            cid_to_gid,
        });
        if let Some(reference) = reference {
            let stream_digest = font_stream_digest(&font);
            font_cache.insert(reference, stream_digest, Rc::clone(&font));
        }
        fonts.insert(resource_name, font);
    }
    Ok(fonts)
}

pub(crate) struct ExtGraphicsStates {
    pub states: BTreeMap<String, ExtGraphicsState>,
}

pub(crate) fn ext_graphics_states_from_resources(
    resources: &BTreeMap<String, Value>,
    resolve: impl Fn(&Value) -> Result<Value, DocsightError>,
    decode_stream_value: impl Fn(&Value) -> Result<Vec<u8>, DocsightError>,
    font_cache: &FontCache,
) -> Result<ExtGraphicsStates, DocsightError> {
    let Some(resource_value) = resources.get("ExtGState") else {
        return Ok(ExtGraphicsStates {
            states: BTreeMap::new(),
        });
    };
    let resource_dict = match resolve(resource_value)? {
        Value::Dict(dict) => dict,
        _ => return Err(malformed("ExtGState resource must resolve to a dictionary")),
    };
    let mut result = BTreeMap::new();
    for (name, value) in resource_dict {
        let dict = match resolve(&value)? {
            Value::Dict(dict) => dict,
            _ => return Err(malformed("ExtGState entry must resolve to a dictionary")),
        };
        let mut state = ExtGraphicsState::default();
        for (key, value) in dict {
            match key.as_str() {
                "Type" => match resolve(&value)? {
                    Value::Name(value) if value == "ExtGState" => {}
                    _ => return Err(malformed("ExtGState Type must be ExtGState")),
                },
                "ca" => state.fill_alpha = Some(ext_alpha(&resolve(&value)?)?),
                "CA" => state.stroke_alpha = Some(ext_alpha(&resolve(&value)?)?),
                "LW" => {
                    let width = ext_number(&resolve(&value)?)?;
                    if width < 0.0 {
                        return Err(malformed("ExtGState LW must be non-negative"));
                    }
                    state.line_width = Some(width);
                }
                "LC" => {
                    let value = ext_integer(&resolve(&value)?)?;
                    state.line_cap = Some(line_cap(value as f32)?);
                }
                "LJ" => {
                    let value = ext_integer(&resolve(&value)?)?;
                    state.line_join = Some(line_join(value as f32)?);
                }
                "ML" => {
                    let limit = ext_number(&resolve(&value)?)?;
                    if limit < 1.0 {
                        return Err(malformed("ExtGState ML must be at least one"));
                    }
                    state.miter_limit = Some(limit);
                }
                "D" => state.dash = Some(ext_dash(&resolve(&value)?, &resolve)?),
                "Font" => {
                    let Value::Array(values) = resolve(&value)? else {
                        return Err(malformed("ExtGState Font must be an array"));
                    };
                    if values.len() != 2 {
                        return Err(malformed("ExtGState Font must contain a font and size"));
                    }
                    let size = ext_number(&resolve(&values[1])?)?;
                    let font_resources = BTreeMap::from([(
                        "Font".to_owned(),
                        Value::Dict(BTreeMap::from([(
                            "ExtGStateFont".to_owned(),
                            values[0].clone(),
                        )])),
                    )]);
                    let mut fonts = fonts_from_resources(
                        &font_resources,
                        |font_value| resolve(font_value),
                        |font_value| decode_stream_value(font_value),
                        font_cache,
                    )?;
                    let font = fonts
                        .remove("ExtGStateFont")
                        .ok_or_else(|| malformed("ExtGState Font could not be resolved"))?;
                    state.font = Some((font, size));
                }
                "RI" => match resolve(&value)? {
                    Value::Name(intent) => validate_rendering_intent(&intent)?,
                    _ => return Err(malformed("ExtGState RI must be a name")),
                },
                "FL" => {
                    let flatness = ext_number(&resolve(&value)?)?;
                    if !(0.0..=100.0).contains(&flatness) {
                        return Err(malformed("ExtGState FL must be between zero and 100"));
                    }
                }
                "SA" | "TK" => match resolve(&value)? {
                    Value::Bool(_) => {
                        state.ignored_keys.insert(key);
                    }
                    _ => {
                        return Err(malformed(format!("ExtGState {key} must be boolean")));
                    }
                },
                "SM" => {
                    let smoothness = ext_number(&resolve(&value)?)?;
                    if !(0.0..=1.0).contains(&smoothness) {
                        return Err(malformed("ExtGState SM must be between zero and one"));
                    }
                    state.ignored_keys.insert(key);
                }
                "HT" | "TR" | "TR2" | "BG" | "BG2" | "UCR" | "UCR2" | "FLT" => {
                    let _ = resolve(&value)?;
                    state.ignored_keys.insert(key);
                }
                "BM" => {
                    state.blend_modes = Some(non_normal_blend_modes(&resolve(&value)?)?);
                }
                "SMask" => match resolve(&value)? {
                    Value::Name(value) if value == "None" => state.soft_mask = Some(false),
                    _ => {
                        state.soft_mask = Some(true);
                    }
                },
                "AIS" => match resolve(&value)? {
                    Value::Bool(false) => {}
                    Value::Bool(true) => {
                        state.ignored_keys.insert(key);
                    }
                    _ => return Err(malformed("ExtGState AIS must be boolean")),
                },
                "OP" | "op" => match resolve(&value)? {
                    Value::Bool(false) => {}
                    Value::Bool(true) => {
                        state.ignored_keys.insert(key);
                    }
                    _ => return Err(malformed("ExtGState overprint value must be boolean")),
                },
                "OPM" => match ext_integer(&resolve(&value)?)? {
                    0 | 1 => {}
                    _ => return Err(malformed("ExtGState OPM must be zero or one")),
                },
                _ => {
                    return Err(DocsightError::UnsupportedFeature {
                        feature: format!("PDF ExtGState entry {key}"),
                    });
                }
            }
        }
        result.insert(name, state);
    }
    Ok(ExtGraphicsStates { states: result })
}

fn ext_number(value: &Value) -> Result<f32, DocsightError> {
    match value {
        Value::Int(value) => Ok(*value as f32),
        Value::Real(value) if value.is_finite() => Ok(*value),
        _ => Err(malformed("ExtGState value must be numeric")),
    }
}

fn ext_integer(value: &Value) -> Result<i64, DocsightError> {
    match value {
        Value::Int(value) => Ok(*value),
        _ => Err(malformed("ExtGState value must be an integer")),
    }
}

fn ext_alpha(value: &Value) -> Result<f32, DocsightError> {
    let alpha = ext_number(value)?;
    if !(0.0..=1.0).contains(&alpha) {
        return Err(malformed("ExtGState alpha must be between zero and one"));
    }
    Ok(alpha)
}

fn ext_dash(
    value: &Value,
    resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
) -> Result<(Vec<f32>, f32), DocsightError> {
    let Value::Array(values) = value else {
        return Err(malformed("ExtGState D must be an array"));
    };
    if values.len() != 2 {
        return Err(malformed("ExtGState D must contain a dash array and phase"));
    }
    let dash_values = match resolve(&values[0])? {
        Value::Array(values) => values,
        _ => return Err(malformed("ExtGState D pattern must be an array")),
    };
    if dash_values.len() > MAX_DASH_ENTRIES {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF dash entries".to_owned(),
            limit: MAX_DASH_ENTRIES as u64,
        });
    }
    let dash = dash_values
        .iter()
        .map(|value| resolve(value).and_then(|value| ext_number(&value)))
        .collect::<Result<Vec<_>, _>>()?;
    validate_dash_pattern(&dash)?;
    let phase = ext_number(&resolve(&values[1])?)?;
    if phase < 0.0 {
        return Err(malformed("ExtGState D phase must be non-negative"));
    }
    Ok((dash, phase))
}

fn non_normal_blend_modes(value: &Value) -> Result<Vec<String>, DocsightError> {
    match value {
        Value::Name(value) if value == "Normal" || value == "Compatible" => Ok(Vec::new()),
        Value::Array(values) => {
            let mut modes = Vec::new();
            for value in values {
                match value {
                    Value::Name(name) if name == "Normal" || name == "Compatible" => {}
                    Value::Name(name) => {
                        if !modes.contains(name) {
                            modes.push(name.clone());
                        }
                    }
                    _ => {
                        return Err(malformed("ExtGState BM must be a name or name array"));
                    }
                }
            }
            Ok(modes)
        }
        Value::Name(value) => Ok(vec![value.clone()]),
        _ => Err(malformed("ExtGState BM must be a name or name array")),
    }
}

impl CidWidths {
    fn parse(
        dict: &BTreeMap<String, Value>,
        resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
    ) -> Result<Self, DocsightError> {
        let default = match dict.get("DW") {
            Some(value) => font_width(&resolve(value)?)?,
            None => 1000.0,
        };
        let mut widths = BTreeMap::new();
        if let Some(value) = dict.get("W") {
            let Value::Array(values) = resolve(value)? else {
                return Err(malformed("CID W must be an array"));
            };
            let mut items = values.iter();
            while let Some(start) = items.next() {
                let start = cid_code(start)?;
                let next = items
                    .next()
                    .ok_or_else(|| malformed("incomplete CID width entry"))?;
                match next {
                    Value::Array(entries) => {
                        for (offset, width) in entries.iter().enumerate() {
                            let offset = u16::try_from(offset)
                                .map_err(|_| malformed("CID width range overflow"))?;
                            let code = start
                                .checked_add(offset)
                                .ok_or_else(|| malformed("CID width range overflow"))?;
                            if widths.insert(code, font_width(width)?).is_some() {
                                return Err(malformed("overlapping CID width ranges"));
                            }
                        }
                    }
                    end => {
                        let end = cid_code(end)?;
                        if end < start {
                            return Err(malformed("reversed CID width range"));
                        }
                        let width = font_width(
                            items
                                .next()
                                .ok_or_else(|| malformed("missing CID range width"))?,
                        )?;
                        for code in start..=end {
                            if widths.insert(code, width).is_some() {
                                return Err(malformed("overlapping CID width ranges"));
                            }
                        }
                    }
                }
            }
        }
        Ok(Self { default, widths })
    }

    fn advance(&self, bytes: &[u8]) -> Result<f32, DocsightError> {
        if !bytes.len().is_multiple_of(2) {
            return Err(malformed(
                "Identity-H text requires two-byte character codes",
            ));
        }
        let mut width = 0.0;
        for code in bytes.chunks_exact(2) {
            let code = u16::from_be_bytes([code[0], code[1]]);
            width += self.widths.get(&code).copied().unwrap_or(self.default);
            if !width.is_finite() {
                return Err(malformed("CID text width overflow"));
            }
        }
        Ok(width)
    }
}

#[cfg(test)]
mod cid_width_tests {
    use super::*;

    #[test]
    fn resolves_array_range_and_default_widths() -> Result<(), DocsightError> {
        let dict = BTreeMap::from([
            ("DW".to_owned(), Value::Int(900)),
            (
                "W".to_owned(),
                Value::Array(vec![
                    Value::Int(1),
                    Value::Array(vec![Value::Int(300), Value::Real(450.5)]),
                    Value::Int(3),
                    Value::Int(4),
                    Value::Int(600),
                ]),
            ),
        ]);
        let widths = CidWidths::parse(&dict, &|value| Ok(value.clone()))?;
        assert_eq!(widths.advance(&[0, 1, 0, 2, 0, 3, 0, 4, 0, 5])?, 2850.5);
        assert!(widths.advance(&[0]).is_err());
        assert_eq!(
            CidWidths::parse(&BTreeMap::new(), &|value| Ok(value.clone()))?.advance(&[255, 255])?,
            1000.0
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_width_ranges() {
        for values in [
            vec![Value::Int(-1), Value::Array(vec![Value::Int(1)])],
            vec![Value::Int(65536), Value::Array(vec![Value::Int(1)])],
            vec![
                Value::Int(65535),
                Value::Array(vec![Value::Int(1), Value::Int(1)]),
            ],
            vec![Value::Int(1)],
            vec![Value::Int(2), Value::Int(1), Value::Int(300)],
            vec![Value::Int(1), Value::Int(2)],
            vec![Value::Int(1), Value::Array(vec![Value::Int(-1)])],
            vec![
                Value::Int(1),
                Value::Int(2),
                Value::Int(300),
                Value::Int(2),
                Value::Array(vec![Value::Int(400)]),
            ],
        ] {
            let dict = BTreeMap::from([("W".to_owned(), Value::Array(values))]);
            assert!(CidWidths::parse(&dict, &|value| Ok(value.clone())).is_err());
        }
    }

    #[test]
    fn font_cache_shares_aliased_objects_and_evicts_lru_entries() -> Result<(), DocsightError> {
        let font_ref = ObjectRef {
            number: 4,
            generation: 0,
        };
        let font_dict = Value::Dict(BTreeMap::from([
            ("Type".to_owned(), Value::Name("Font".to_owned())),
            ("Subtype".to_owned(), Value::Name("Type1".to_owned())),
            ("BaseFont".to_owned(), Value::Name("Helvetica".to_owned())),
        ]));
        let resources = BTreeMap::from([(
            "Font".to_owned(),
            Value::Dict(BTreeMap::from([
                ("F1".to_owned(), Value::Ref(font_ref)),
                ("F2".to_owned(), Value::Ref(font_ref)),
            ])),
        )]);
        let cache = FontCache::new();
        let fonts = fonts_from_resources(
            &resources,
            |value| match value {
                Value::Ref(reference) if *reference == font_ref => Ok(font_dict.clone()),
                _ => Ok(value.clone()),
            },
            |_| Err(malformed("unexpected stream decode")),
            &cache,
        )?;
        assert_eq!(cache.len(), 1);
        assert!(Rc::ptr_eq(&fonts["F1"], &fonts["F2"]));

        let make_font = |name: &str| {
            Rc::new(FontInfo {
                bold: false,
                base_font: name.to_owned(),
                decoder: FontDecoder::Ascii,
                cid_widths: None,
                simple_widths: None,
                outline: None,
                cid_identity: false,
                cid_to_gid: None,
            })
        };
        let font_a = make_font("Alpha");
        let font_b = make_font("Beta");
        let font_c = make_font("Zeta");
        let size_a = font_cache_size(&font_a);
        let size_b = font_cache_size(&font_b);
        let size_c = font_cache_size(&font_c);
        let budget = size_a.saturating_add(size_b);
        let tight = FontCache::with_limits(8, budget);
        let ref_a = ObjectRef {
            number: 1,
            generation: 0,
        };
        let ref_b = ObjectRef {
            number: 2,
            generation: 0,
        };
        let ref_c = ObjectRef {
            number: 3,
            generation: 0,
        };
        let digest_a = font_stream_digest(&font_a);
        let digest_b = font_stream_digest(&font_b);
        let digest_c = font_stream_digest(&font_c);
        tight.insert(ref_a, digest_a, font_a);
        tight.insert(ref_b, digest_b, font_b);
        assert!(tight.get(ref_a, digest_a).is_some());
        tight.insert(ref_c, digest_c, font_c);
        assert_eq!(tight.len(), 2);
        assert!(tight.get(ref_b, digest_b).is_none());
        assert!(tight.get(ref_a, digest_a).is_some());
        assert!(tight.get(ref_c, digest_c).is_some());
        assert_eq!(tight.accounted_bytes(), size_a.saturating_add(size_c));
        assert!(tight.accounted_bytes() <= budget);
        Ok(())
    }

    #[test]
    fn glyph_name_reverse_table_is_sorted_and_matches_linear_lookup() {
        for pair in GLYPH_NAMES_BY_CHAR.windows(2) {
            assert!(pair[0].0 < pair[1].0);
        }
        for &(_, character) in GLYPH_NAMES {
            let linear = GLYPH_NAMES
                .iter()
                .find(|&&(_, candidate)| candidate == character)
                .map(|&(name, _)| name);
            assert_eq!(character_glyph_name(character), linear);
        }
        assert_eq!(character_glyph_name('\u{2022}'), Some("bullet"));
        assert_eq!(character_glyph_name('\u{2122}'), Some("trademark"));
        assert_eq!(character_glyph_name('\u{10ffff}'), None);
    }

    #[test]
    fn flat_to_unicode_decodes_bfchar_bfrange_multibyte_and_surrogates() -> Result<(), DocsightError>
    {
        let cmap = br#"
/CIDInit /ProcSet findresource begin
begincmap
2 beginbfchar
<01> <0041>
<0201> <D83DDE00>
endbfchar
2 beginbfrange
<03> <05> <0061>
<0010> <0011> [<00660069> <00E9>]
endbfrange
endcmap
"#;
        let map = parse_to_unicode(cmap)?;
        let decoded = map.decode(&[0x02, 0x01, 0x01, 0x03, 0x05, 0x00, 0x10, 0x00, 0x11, 0xfe])?;
        assert_eq!(decoded.text, "\u{1f600}Aacfié\u{fffd}");
        assert_eq!(decoded.total_codes, 7);
        assert_eq!(decoded.unmapped_codes, 1);

        let duplicate = br#"
2 beginbfchar
<01> <0041>
<01> <0042>
endbfchar
"#;
        assert!(parse_to_unicode(duplicate).is_err());

        let mut clip_arena = ClipArena::default();
        let clip_a = ClipRegion {
            polygons: vec![vec![
                Point { x: 0.0, y: 0.0 },
                Point { x: 1.0, y: 0.0 },
                Point { x: 0.0, y: 1.0 },
            ]],
            even_odd: false,
        };
        let clip_b = clip_a.clone();
        let clip_c = ClipRegion {
            polygons: clip_a.polygons.clone(),
            even_odd: true,
        };
        let id_a = clip_arena.intern(clip_a)?;
        let id_b = clip_arena.intern(clip_b)?;
        let id_c = clip_arena.intern(clip_c)?;
        assert_eq!(id_a, id_b);
        assert_ne!(id_a, id_c);
        Ok(())
    }
}

fn cid_code(value: &Value) -> Result<u16, DocsightError> {
    match value {
        Value::Int(value) => u16::try_from(*value).map_err(|_| malformed("CID outside 0..65535")),
        _ => Err(malformed("CID must be an integer")),
    }
}

fn font_width(value: &Value) -> Result<f32, DocsightError> {
    let width = match value {
        Value::Int(value) => *value as f32,
        Value::Real(value) => *value,
        _ => return Err(malformed("font width must be a number")),
    };
    if !width.is_finite() || width < 0.0 {
        return Err(malformed("font width must be finite and non-negative"));
    }
    Ok(width)
}

struct DecodedText {
    text: String,
    total_codes: u64,
    unmapped_codes: u64,
}

impl FontDecoder {
    fn decode(&self, bytes: &[u8]) -> Result<DecodedText, DocsightError> {
        match self {
            Self::Ascii => Ok(DecodedText {
                text: decode_ascii(bytes)?,
                total_codes: bytes.len() as u64,
                unmapped_codes: 0,
            }),
            Self::WinAnsi => Ok(DecodedText {
                text: decode_win_ansi(bytes)?,
                total_codes: bytes.len() as u64,
                unmapped_codes: 0,
            }),
            Self::Simple(encoding) => {
                let mut unmapped_codes = 0_u64;
                let text = bytes
                    .iter()
                    .map(|byte| match encoding.characters[usize::from(*byte)] {
                        Some(ch) => ch,
                        None => {
                            unmapped_codes = unmapped_codes.saturating_add(1);
                            char::REPLACEMENT_CHARACTER
                        }
                    })
                    .collect();
                Ok(DecodedText {
                    text,
                    total_codes: bytes.len() as u64,
                    unmapped_codes,
                })
            }
            Self::GlyphIdentity(program) => {
                if !bytes.len().is_multiple_of(2) {
                    return Err(malformed(
                        "Identity-H text requires two-byte character codes",
                    ));
                }
                let mut total_codes = 0_u64;
                let mut unmapped_codes = 0_u64;
                let mut text = String::new();
                for code in bytes.chunks_exact(2) {
                    total_codes = total_codes.saturating_add(1);
                    match program.unicode_for_glyph(u16::from_be_bytes([code[0], code[1]])) {
                        Some(ch) => text.push(ch),
                        None => unmapped_codes = unmapped_codes.saturating_add(1),
                    }
                }
                Ok(DecodedText {
                    text,
                    total_codes,
                    unmapped_codes,
                })
            }
            Self::ToUnicode(map) => map.decode(bytes),
        }
    }
}

impl ToUnicodeMap {
    fn decode(&self, bytes: &[u8]) -> Result<DecodedText, DocsightError> {
        let mut cursor = 0usize;
        let mut output = String::new();
        let mut total_codes = 0_u64;
        let mut unmapped_codes = 0_u64;
        let skip = self.min_code_len.max(1);
        while cursor < bytes.len() {
            total_codes = total_codes.saturating_add(1);
            let mut matched = false;
            for table in &self.tables {
                let Some(end) = cursor.checked_add(table.code_len) else {
                    continue;
                };
                let Some(slice) = bytes.get(cursor..end) else {
                    continue;
                };
                let code = pack_code_be(slice);
                if let Ok(index) = table
                    .entries
                    .binary_search_by_key(&code, |entry| entry.code)
                {
                    let entry = table.entries[index];
                    let start = entry.target_offset as usize;
                    let stop = start.saturating_add(entry.target_len as usize);
                    if let Some(value) = self.arena.get(start..stop) {
                        output.push_str(value);
                        cursor = end;
                        matched = true;
                        break;
                    }
                }
            }
            if !matched {
                output.push(char::REPLACEMENT_CHARACTER);
                unmapped_codes = unmapped_codes.saturating_add(1);
                cursor = cursor.saturating_add(skip);
            }
        }
        Ok(DecodedText {
            text: output,
            total_codes,
            unmapped_codes,
        })
    }
}

fn pack_code_be(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .fold(0_u32, |value, &byte| (value << 8) | u32::from(byte))
}

fn parse_simple_widths(
    dict: &BTreeMap<String, Value>,
    descriptor: &BTreeMap<String, Value>,
    resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
) -> Result<Option<[f32; 256]>, DocsightError> {
    let Some(value) = dict.get("Widths") else {
        return Ok(None);
    };
    let Value::Array(values) = resolve(value)? else {
        return Err(malformed("simple font Widths must be an array"));
    };
    let code = |key: &str| -> Result<u8, DocsightError> {
        let value = resolve(
            dict.get(key)
                .ok_or_else(|| malformed(format!("simple font has Widths but no {key}")))?,
        )?;
        match value {
            Value::Int(value) => u8::try_from(value)
                .map_err(|_| malformed(format!("simple font {key} exceeds one byte"))),
            _ => Err(malformed(format!("simple font {key} must be an integer"))),
        }
    };
    let first = code("FirstChar")?;
    let last = code("LastChar")?;
    if last < first || values.len() != usize::from(last - first) + 1 {
        return Err(malformed(
            "simple font Widths does not match FirstChar and LastChar",
        ));
    }
    let missing = match descriptor.get("MissingWidth") {
        Some(value) => font_width(&resolve(value)?)?,
        None => 0.0,
    };
    let mut widths = [missing; 256];
    for (index, value) in values.iter().enumerate() {
        widths[usize::from(first) + index] = font_width(&resolve(value)?)?;
    }
    Ok(Some(widths))
}

pub(crate) fn character_glyph_name(character: char) -> Option<&'static str> {
    GLYPH_NAMES_BY_CHAR
        .binary_search_by_key(&character, |&(candidate, _)| candidate)
        .ok()
        .map(|index| GLYPH_NAMES_BY_CHAR[index].1)
}

const GLYPH_NAMES_BY_CHAR: &[(char, &str)] = &[
    ('\u{20}', "space"),
    ('\u{21}', "exclam"),
    ('\u{22}', "quotedbl"),
    ('\u{23}', "numbersign"),
    ('\u{24}', "dollar"),
    ('\u{25}', "percent"),
    ('\u{26}', "ampersand"),
    ('\u{27}', "quotesingle"),
    ('\u{28}', "parenleft"),
    ('\u{29}', "parenright"),
    ('\u{2a}', "asterisk"),
    ('\u{2b}', "plus"),
    ('\u{2c}', "comma"),
    ('\u{2d}', "hyphen"),
    ('\u{2e}', "period"),
    ('\u{2f}', "slash"),
    ('\u{30}', "zero"),
    ('\u{31}', "one"),
    ('\u{32}', "two"),
    ('\u{33}', "three"),
    ('\u{34}', "four"),
    ('\u{35}', "five"),
    ('\u{36}', "six"),
    ('\u{37}', "seven"),
    ('\u{38}', "eight"),
    ('\u{39}', "nine"),
    ('\u{3a}', "colon"),
    ('\u{3b}', "semicolon"),
    ('\u{3c}', "less"),
    ('\u{3d}', "equal"),
    ('\u{3e}', "greater"),
    ('\u{3f}', "question"),
    ('\u{40}', "at"),
    ('\u{41}', "A"),
    ('\u{42}', "B"),
    ('\u{43}', "C"),
    ('\u{44}', "D"),
    ('\u{45}', "E"),
    ('\u{46}', "F"),
    ('\u{47}', "G"),
    ('\u{48}', "H"),
    ('\u{49}', "I"),
    ('\u{4a}', "J"),
    ('\u{4b}', "K"),
    ('\u{4c}', "L"),
    ('\u{4d}', "M"),
    ('\u{4e}', "N"),
    ('\u{4f}', "O"),
    ('\u{50}', "P"),
    ('\u{51}', "Q"),
    ('\u{52}', "R"),
    ('\u{53}', "S"),
    ('\u{54}', "T"),
    ('\u{55}', "U"),
    ('\u{56}', "V"),
    ('\u{57}', "W"),
    ('\u{58}', "X"),
    ('\u{59}', "Y"),
    ('\u{5a}', "Z"),
    ('\u{5b}', "bracketleft"),
    ('\u{5c}', "backslash"),
    ('\u{5d}', "bracketright"),
    ('\u{5e}', "asciicircum"),
    ('\u{5f}', "underscore"),
    ('\u{60}', "grave"),
    ('\u{61}', "a"),
    ('\u{62}', "b"),
    ('\u{63}', "c"),
    ('\u{64}', "d"),
    ('\u{65}', "e"),
    ('\u{66}', "f"),
    ('\u{67}', "g"),
    ('\u{68}', "h"),
    ('\u{69}', "i"),
    ('\u{6a}', "j"),
    ('\u{6b}', "k"),
    ('\u{6c}', "l"),
    ('\u{6d}', "m"),
    ('\u{6e}', "n"),
    ('\u{6f}', "o"),
    ('\u{70}', "p"),
    ('\u{71}', "q"),
    ('\u{72}', "r"),
    ('\u{73}', "s"),
    ('\u{74}', "t"),
    ('\u{75}', "u"),
    ('\u{76}', "v"),
    ('\u{77}', "w"),
    ('\u{78}', "x"),
    ('\u{79}', "y"),
    ('\u{7a}', "z"),
    ('\u{7b}', "braceleft"),
    ('\u{7c}', "bar"),
    ('\u{7d}', "braceright"),
    ('\u{7e}', "asciitilde"),
    ('\u{a0}', "nbspace"),
    ('\u{a1}', "exclamdown"),
    ('\u{a2}', "cent"),
    ('\u{a3}', "sterling"),
    ('\u{a4}', "currency"),
    ('\u{a5}', "yen"),
    ('\u{a6}', "brokenbar"),
    ('\u{a7}', "section"),
    ('\u{a8}', "dieresis"),
    ('\u{a9}', "copyright"),
    ('\u{aa}', "ordfeminine"),
    ('\u{ab}', "guillemotleft"),
    ('\u{ac}', "logicalnot"),
    ('\u{ad}', "hyphensoft"),
    ('\u{ae}', "registered"),
    ('\u{af}', "macron"),
    ('\u{b0}', "degree"),
    ('\u{b1}', "plusminus"),
    ('\u{b2}', "twosuperior"),
    ('\u{b3}', "threesuperior"),
    ('\u{b4}', "acute"),
    ('\u{b5}', "mu"),
    ('\u{b6}', "paragraph"),
    ('\u{b7}', "periodcentered"),
    ('\u{b8}', "cedilla"),
    ('\u{b9}', "onesuperior"),
    ('\u{ba}', "ordmasculine"),
    ('\u{bb}', "guillemotright"),
    ('\u{bc}', "onequarter"),
    ('\u{bd}', "onehalf"),
    ('\u{be}', "threequarters"),
    ('\u{bf}', "questiondown"),
    ('\u{c0}', "Agrave"),
    ('\u{c1}', "Aacute"),
    ('\u{c2}', "Acircumflex"),
    ('\u{c3}', "Atilde"),
    ('\u{c4}', "Adieresis"),
    ('\u{c5}', "Aring"),
    ('\u{c6}', "AE"),
    ('\u{c7}', "Ccedilla"),
    ('\u{c8}', "Egrave"),
    ('\u{c9}', "Eacute"),
    ('\u{ca}', "Ecircumflex"),
    ('\u{cb}', "Edieresis"),
    ('\u{cc}', "Igrave"),
    ('\u{cd}', "Iacute"),
    ('\u{ce}', "Icircumflex"),
    ('\u{cf}', "Idieresis"),
    ('\u{d0}', "Eth"),
    ('\u{d1}', "Ntilde"),
    ('\u{d2}', "Ograve"),
    ('\u{d3}', "Oacute"),
    ('\u{d4}', "Ocircumflex"),
    ('\u{d5}', "Otilde"),
    ('\u{d6}', "Odieresis"),
    ('\u{d7}', "multiply"),
    ('\u{d8}', "Oslash"),
    ('\u{d9}', "Ugrave"),
    ('\u{da}', "Uacute"),
    ('\u{db}', "Ucircumflex"),
    ('\u{dc}', "Udieresis"),
    ('\u{dd}', "Yacute"),
    ('\u{de}', "Thorn"),
    ('\u{df}', "germandbls"),
    ('\u{e0}', "agrave"),
    ('\u{e1}', "aacute"),
    ('\u{e2}', "acircumflex"),
    ('\u{e3}', "atilde"),
    ('\u{e4}', "adieresis"),
    ('\u{e5}', "aring"),
    ('\u{e6}', "ae"),
    ('\u{e7}', "ccedilla"),
    ('\u{e8}', "egrave"),
    ('\u{e9}', "eacute"),
    ('\u{ea}', "ecircumflex"),
    ('\u{eb}', "edieresis"),
    ('\u{ec}', "igrave"),
    ('\u{ed}', "iacute"),
    ('\u{ee}', "icircumflex"),
    ('\u{ef}', "idieresis"),
    ('\u{f0}', "eth"),
    ('\u{f1}', "ntilde"),
    ('\u{f2}', "ograve"),
    ('\u{f3}', "oacute"),
    ('\u{f4}', "ocircumflex"),
    ('\u{f5}', "otilde"),
    ('\u{f6}', "odieresis"),
    ('\u{f7}', "divide"),
    ('\u{f8}', "oslash"),
    ('\u{f9}', "ugrave"),
    ('\u{fa}', "uacute"),
    ('\u{fb}', "ucircumflex"),
    ('\u{fc}', "udieresis"),
    ('\u{fd}', "yacute"),
    ('\u{fe}', "thorn"),
    ('\u{ff}', "ydieresis"),
    ('\u{131}', "dotlessi"),
    ('\u{141}', "Lslash"),
    ('\u{142}', "lslash"),
    ('\u{152}', "OE"),
    ('\u{153}', "oe"),
    ('\u{160}', "Scaron"),
    ('\u{161}', "scaron"),
    ('\u{178}', "Ydieresis"),
    ('\u{17d}', "Zcaron"),
    ('\u{17e}', "zcaron"),
    ('\u{192}', "florin"),
    ('\u{2c6}', "circumflex"),
    ('\u{2c7}', "caron"),
    ('\u{2d8}', "breve"),
    ('\u{2d9}', "dotaccent"),
    ('\u{2da}', "ring"),
    ('\u{2db}', "ogonek"),
    ('\u{2dc}', "tilde"),
    ('\u{2dd}', "hungarumlaut"),
    ('\u{3a9}', "Omega"),
    ('\u{3c0}', "pi"),
    ('\u{2013}', "endash"),
    ('\u{2014}', "emdash"),
    ('\u{2018}', "quoteleft"),
    ('\u{2019}', "quoteright"),
    ('\u{201a}', "quotesinglbase"),
    ('\u{201c}', "quotedblleft"),
    ('\u{201d}', "quotedblright"),
    ('\u{201e}', "quotedblbase"),
    ('\u{2020}', "dagger"),
    ('\u{2021}', "daggerdbl"),
    ('\u{2022}', "bullet"),
    ('\u{2026}', "ellipsis"),
    ('\u{2030}', "perthousand"),
    ('\u{2039}', "guilsinglleft"),
    ('\u{203a}', "guilsinglright"),
    ('\u{2044}', "fraction"),
    ('\u{207f}', "nsuperior"),
    ('\u{20ac}', "Euro"),
    ('\u{2122}', "trademark"),
    ('\u{2190}', "arrowleft"),
    ('\u{2192}', "arrowright"),
    ('\u{2202}', "partialdiff"),
    ('\u{2206}', "Delta"),
    ('\u{220f}', "product"),
    ('\u{2211}', "summation"),
    ('\u{2212}', "minus"),
    ('\u{221a}', "radical"),
    ('\u{221e}', "infinity"),
    ('\u{222b}', "integral"),
    ('\u{2248}', "approxequal"),
    ('\u{2260}', "notequal"),
    ('\u{2264}', "lessequal"),
    ('\u{2265}', "greaterequal"),
    ('\u{25ca}', "lozenge"),
    ('\u{f8ff}', "apple"),
    ('\u{fb01}', "fi"),
    ('\u{fb02}', "fl"),
];

pub(crate) fn named_encoding_character(
    name: &str,
    code: u8,
) -> Result<Option<char>, DocsightError> {
    match name {
        "WinAnsiEncoding" => Ok(win_ansi_character(code).ok()),
        "MacRomanEncoding" => Ok(mac_roman_character(code)),
        "StandardEncoding" => {
            let name = match code {
                39 => Some("quoteright"),
                96 => Some("quoteleft"),
                32..=126 => return Ok(char::from_u32(u32::from(code))),
                161 => Some("exclamdown"),
                162 => Some("cent"),
                163 => Some("sterling"),
                164 => Some("fraction"),
                165 => Some("yen"),
                166 => Some("florin"),
                167 => Some("section"),
                168 => Some("currency"),
                169 => Some("quotesingle"),
                170 => Some("quotedblleft"),
                171 => Some("guillemotleft"),
                172 => Some("guilsinglleft"),
                173 => Some("guilsinglright"),
                174 => Some("fi"),
                175 => Some("fl"),
                177 => Some("endash"),
                178 => Some("dagger"),
                179 => Some("daggerdbl"),
                180 => Some("periodcentered"),
                182 => Some("paragraph"),
                183 => Some("bullet"),
                184 => Some("quotesinglbase"),
                185 => Some("quotedblbase"),
                186 => Some("quotedblright"),
                187 => Some("guillemotright"),
                188 => Some("ellipsis"),
                189 => Some("perthousand"),
                191 => Some("questiondown"),
                193 => Some("grave"),
                194 => Some("acute"),
                195 => Some("circumflex"),
                196 => Some("tilde"),
                197 => Some("macron"),
                198 => Some("breve"),
                199 => Some("dotaccent"),
                200 => Some("dieresis"),
                202 => Some("ring"),
                203 => Some("cedilla"),
                205 => Some("hungarumlaut"),
                206 => Some("ogonek"),
                207 => Some("caron"),
                208 => Some("emdash"),
                225 => Some("AE"),
                227 => Some("ordfeminine"),
                232 => Some("Lslash"),
                233 => Some("Oslash"),
                234 => Some("OE"),
                235 => Some("ordmasculine"),
                241 => Some("ae"),
                245 => Some("dotlessi"),
                248 => Some("lslash"),
                249 => Some("oslash"),
                250 => Some("oe"),
                251 => Some("germandbls"),
                _ => None,
            };
            Ok(name.and_then(glyph_name_character))
        }
        _ => Err(DocsightError::UnsupportedFeature {
            feature: format!("PDF font encoding {name}"),
        }),
    }
}

fn decoder_from_encoding(encoding: Option<&Value>) -> Result<FontDecoder, DocsightError> {
    match encoding {
        None => Ok(FontDecoder::Ascii),
        Some(Value::Name(name)) if name == "WinAnsiEncoding" => Ok(FontDecoder::WinAnsi),
        Some(Value::Name(name)) => Err(DocsightError::UnsupportedFeature {
            feature: format!("PDF font encoding {name}"),
        }),
        Some(Value::Dict(dict)) => simple_encoding(dict),
        Some(_) => Err(malformed("font Encoding must be a name or dictionary")),
    }
}

fn decode_ascii(bytes: &[u8]) -> Result<String, DocsightError> {
    if bytes.iter().any(|byte| !(32..=126).contains(byte)) {
        return Err(DocsightError::UnsupportedFeature {
            feature: "non-ASCII PDF text without an explicit supported encoding".to_owned(),
        });
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| malformed("PDF text is not valid ASCII"))
}

fn decode_win_ansi(bytes: &[u8]) -> Result<String, DocsightError> {
    bytes.iter().map(|byte| win_ansi_character(*byte)).collect()
}

const GLYPH_NAMES: &[(&str, char)] = &[
    ("A", '\u{41}'),
    ("AE", '\u{c6}'),
    ("Aacute", '\u{c1}'),
    ("Acircumflex", '\u{c2}'),
    ("Adieresis", '\u{c4}'),
    ("Agrave", '\u{c0}'),
    ("Aring", '\u{c5}'),
    ("Atilde", '\u{c3}'),
    ("B", '\u{42}'),
    ("C", '\u{43}'),
    ("Ccedilla", '\u{c7}'),
    ("D", '\u{44}'),
    ("Delta", '\u{2206}'),
    ("E", '\u{45}'),
    ("Eacute", '\u{c9}'),
    ("Ecircumflex", '\u{ca}'),
    ("Edieresis", '\u{cb}'),
    ("Egrave", '\u{c8}'),
    ("Eth", '\u{d0}'),
    ("Euro", '\u{20ac}'),
    ("F", '\u{46}'),
    ("G", '\u{47}'),
    ("H", '\u{48}'),
    ("I", '\u{49}'),
    ("Iacute", '\u{cd}'),
    ("Icircumflex", '\u{ce}'),
    ("Idieresis", '\u{cf}'),
    ("Igrave", '\u{cc}'),
    ("J", '\u{4a}'),
    ("K", '\u{4b}'),
    ("L", '\u{4c}'),
    ("Lslash", '\u{141}'),
    ("M", '\u{4d}'),
    ("N", '\u{4e}'),
    ("Ntilde", '\u{d1}'),
    ("O", '\u{4f}'),
    ("OE", '\u{152}'),
    ("Oacute", '\u{d3}'),
    ("Ocircumflex", '\u{d4}'),
    ("Odieresis", '\u{d6}'),
    ("Ograve", '\u{d2}'),
    ("Omega", '\u{3a9}'),
    ("Oslash", '\u{d8}'),
    ("Otilde", '\u{d5}'),
    ("P", '\u{50}'),
    ("Q", '\u{51}'),
    ("R", '\u{52}'),
    ("S", '\u{53}'),
    ("Scaron", '\u{160}'),
    ("T", '\u{54}'),
    ("Thorn", '\u{de}'),
    ("U", '\u{55}'),
    ("Uacute", '\u{da}'),
    ("Ucircumflex", '\u{db}'),
    ("Udieresis", '\u{dc}'),
    ("Ugrave", '\u{d9}'),
    ("V", '\u{56}'),
    ("W", '\u{57}'),
    ("X", '\u{58}'),
    ("Y", '\u{59}'),
    ("Yacute", '\u{dd}'),
    ("Ydieresis", '\u{178}'),
    ("Z", '\u{5a}'),
    ("Zcaron", '\u{17d}'),
    ("a", '\u{61}'),
    ("aacute", '\u{e1}'),
    ("acircumflex", '\u{e2}'),
    ("acute", '\u{b4}'),
    ("adieresis", '\u{e4}'),
    ("ae", '\u{e6}'),
    ("agrave", '\u{e0}'),
    ("ampersand", '\u{26}'),
    ("apple", '\u{f8ff}'),
    ("approxequal", '\u{2248}'),
    ("aring", '\u{e5}'),
    ("arrowleft", '\u{2190}'),
    ("arrowright", '\u{2192}'),
    ("asciicircum", '\u{5e}'),
    ("asciitilde", '\u{7e}'),
    ("asterisk", '\u{2a}'),
    ("at", '\u{40}'),
    ("atilde", '\u{e3}'),
    ("b", '\u{62}'),
    ("backslash", '\u{5c}'),
    ("bar", '\u{7c}'),
    ("braceleft", '\u{7b}'),
    ("braceright", '\u{7d}'),
    ("bracketleft", '\u{5b}'),
    ("bracketright", '\u{5d}'),
    ("breve", '\u{2d8}'),
    ("brokenbar", '\u{a6}'),
    ("bullet", '\u{2022}'),
    ("bullet3", '\u{2022}'),
    ("c", '\u{63}'),
    ("caron", '\u{2c7}'),
    ("ccedilla", '\u{e7}'),
    ("cedilla", '\u{b8}'),
    ("cent", '\u{a2}'),
    ("circumflex", '\u{2c6}'),
    ("colon", '\u{3a}'),
    ("comma", '\u{2c}'),
    ("copyright", '\u{a9}'),
    ("currency", '\u{a4}'),
    ("d", '\u{64}'),
    ("dagger", '\u{2020}'),
    ("daggerdbl", '\u{2021}'),
    ("degree", '\u{b0}'),
    ("dieresis", '\u{a8}'),
    ("divide", '\u{f7}'),
    ("dollar", '\u{24}'),
    ("dotaccent", '\u{2d9}'),
    ("dotlessi", '\u{131}'),
    ("e", '\u{65}'),
    ("eacute", '\u{e9}'),
    ("ecircumflex", '\u{ea}'),
    ("edieresis", '\u{eb}'),
    ("egrave", '\u{e8}'),
    ("eight", '\u{38}'),
    ("ellipsis", '\u{2026}'),
    ("emdash", '\u{2014}'),
    ("endash", '\u{2013}'),
    ("equal", '\u{3d}'),
    ("eth", '\u{f0}'),
    ("exclam", '\u{21}'),
    ("exclamdown", '\u{a1}'),
    ("f", '\u{66}'),
    ("fi", '\u{fb01}'),
    ("five", '\u{35}'),
    ("fl", '\u{fb02}'),
    ("florin", '\u{192}'),
    ("four", '\u{34}'),
    ("fraction", '\u{2044}'),
    ("g", '\u{67}'),
    ("germandbls", '\u{df}'),
    ("grave", '\u{60}'),
    ("greater", '\u{3e}'),
    ("greaterequal", '\u{2265}'),
    ("guillemotleft", '\u{ab}'),
    ("guillemotright", '\u{bb}'),
    ("guilsinglleft", '\u{2039}'),
    ("guilsinglright", '\u{203a}'),
    ("h", '\u{68}'),
    ("hungarumlaut", '\u{2dd}'),
    ("hyphen", '\u{2d}'),
    ("hyphensoft", '\u{ad}'),
    ("i", '\u{69}'),
    ("iacute", '\u{ed}'),
    ("icircumflex", '\u{ee}'),
    ("idieresis", '\u{ef}'),
    ("igrave", '\u{ec}'),
    ("infinity", '\u{221e}'),
    ("integral", '\u{222b}'),
    ("j", '\u{6a}'),
    ("k", '\u{6b}'),
    ("l", '\u{6c}'),
    ("less", '\u{3c}'),
    ("lessequal", '\u{2264}'),
    ("logicalnot", '\u{ac}'),
    ("lozenge", '\u{25ca}'),
    ("lslash", '\u{142}'),
    ("m", '\u{6d}'),
    ("macron", '\u{af}'),
    ("minus", '\u{2212}'),
    ("mu", '\u{b5}'),
    ("multiply", '\u{d7}'),
    ("n", '\u{6e}'),
    ("nbspace", '\u{a0}'),
    ("nine", '\u{39}'),
    ("notequal", '\u{2260}'),
    ("nsuperior", '\u{207f}'),
    ("ntilde", '\u{f1}'),
    ("numbersign", '\u{23}'),
    ("o", '\u{6f}'),
    ("oacute", '\u{f3}'),
    ("ocircumflex", '\u{f4}'),
    ("odieresis", '\u{f6}'),
    ("oe", '\u{153}'),
    ("ogonek", '\u{2db}'),
    ("ograve", '\u{f2}'),
    ("one", '\u{31}'),
    ("onehalf", '\u{bd}'),
    ("onequarter", '\u{bc}'),
    ("onesuperior", '\u{b9}'),
    ("ordfeminine", '\u{aa}'),
    ("ordmasculine", '\u{ba}'),
    ("oslash", '\u{f8}'),
    ("otilde", '\u{f5}'),
    ("p", '\u{70}'),
    ("paragraph", '\u{b6}'),
    ("parenleft", '\u{28}'),
    ("parenright", '\u{29}'),
    ("partialdiff", '\u{2202}'),
    ("percent", '\u{25}'),
    ("period", '\u{2e}'),
    ("periodcentered", '\u{b7}'),
    ("perthousand", '\u{2030}'),
    ("pi", '\u{3c0}'),
    ("plus", '\u{2b}'),
    ("plusminus", '\u{b1}'),
    ("product", '\u{220f}'),
    ("q", '\u{71}'),
    ("question", '\u{3f}'),
    ("questiondown", '\u{bf}'),
    ("quotedbl", '\u{22}'),
    ("quotedblbase", '\u{201e}'),
    ("quotedblleft", '\u{201c}'),
    ("quotedblright", '\u{201d}'),
    ("quoteleft", '\u{2018}'),
    ("quoteright", '\u{2019}'),
    ("quotesinglbase", '\u{201a}'),
    ("quotesingle", '\u{27}'),
    ("r", '\u{72}'),
    ("radical", '\u{221a}'),
    ("registered", '\u{ae}'),
    ("ring", '\u{2da}'),
    ("s", '\u{73}'),
    ("scaron", '\u{161}'),
    ("section", '\u{a7}'),
    ("semicolon", '\u{3b}'),
    ("seven", '\u{37}'),
    ("six", '\u{36}'),
    ("slash", '\u{2f}'),
    ("space", '\u{20}'),
    ("sterling", '\u{a3}'),
    ("summation", '\u{2211}'),
    ("t", '\u{74}'),
    ("thorn", '\u{fe}'),
    ("three", '\u{33}'),
    ("threequarters", '\u{be}'),
    ("threesuperior", '\u{b3}'),
    ("tilde", '\u{2dc}'),
    ("trademark", '\u{2122}'),
    ("trademarkserif", '\u{2122}'),
    ("two", '\u{32}'),
    ("twosuperior", '\u{b2}'),
    ("u", '\u{75}'),
    ("uacute", '\u{fa}'),
    ("ucircumflex", '\u{fb}'),
    ("udieresis", '\u{fc}'),
    ("ugrave", '\u{f9}'),
    ("underscore", '\u{5f}'),
    ("v", '\u{76}'),
    ("w", '\u{77}'),
    ("x", '\u{78}'),
    ("y", '\u{79}'),
    ("yacute", '\u{fd}'),
    ("ydieresis", '\u{ff}'),
    ("yen", '\u{a5}'),
    ("z", '\u{7a}'),
    ("zcaron", '\u{17e}'),
    ("zero", '\u{30}'),
];

pub(crate) fn glyph_name_character(name: &str) -> Option<char> {
    let name = name.split_once('.').map_or(name, |(head, _)| head);
    if let Some(rest) = name.strip_prefix("uni")
        && rest.len() == 4
        && let Some(digits) = rest.get(..4)
        && let Ok(code) = u32::from_str_radix(digits, 16)
    {
        return char::from_u32(code);
    }
    if let Some(rest) = name.strip_prefix('u')
        && (4..=6).contains(&rest.len())
        && let Ok(code) = u32::from_str_radix(rest, 16)
    {
        return char::from_u32(code);
    }
    let base = name.split_once('.').map_or(name, |(head, _)| head);
    GLYPH_NAMES
        .binary_search_by(|(candidate, _)| (*candidate).cmp(base))
        .ok()
        .map(|index| GLYPH_NAMES[index].1)
}

fn simple_encoding(dict: &BTreeMap<String, Value>) -> Result<FontDecoder, DocsightError> {
    let mut characters = [None; 256];
    match dict.get("BaseEncoding") {
        Some(Value::Name(name)) if name == "MacRomanEncoding" => {
            for (index, slot) in characters.iter_mut().enumerate() {
                *slot = mac_roman_character(index as u8);
            }
        }
        _ => {
            for (index, slot) in characters.iter_mut().enumerate() {
                *slot = win_ansi_character(index as u8).ok();
            }
        }
    }
    if let Some(value) = dict.get("Differences") {
        let Value::Array(items) = value else {
            return Err(malformed("font Encoding Differences must be an array"));
        };
        let mut code: Option<usize> = None;
        for item in items {
            match item {
                Value::Int(start) if *start >= 0 && *start < 256 => code = Some(*start as usize),
                Value::Int(_) => return Err(malformed("Differences code is out of range")),
                Value::Name(name) => {
                    let slot = code
                        .ok_or_else(|| malformed("Differences must start with a character code"))?;
                    if slot >= 256 {
                        return Err(malformed("Differences code is out of range"));
                    }
                    characters[slot] = glyph_name_character(name);
                    code = Some(slot + 1);
                }
                _ => return Err(malformed("Differences must hold codes and glyph names")),
            }
        }
    }
    Ok(FontDecoder::Simple(Rc::new(SimpleEncoding { characters })))
}

fn mac_roman_character(byte: u8) -> Option<char> {
    if byte < 0x80 {
        return char::from_u32(u32::from(byte));
    }
    crate::font::mac_roman_high(byte)
}

fn win_ansi_character(byte: u8) -> Result<char, DocsightError> {
    let character = match byte {
        32..=126 | 160..=255 => char::from_u32(u32::from(byte)),
        128 => Some('\u{20ac}'),
        130 => Some('\u{201a}'),
        131 => Some('\u{0192}'),
        132 => Some('\u{201e}'),
        133 => Some('\u{2026}'),
        134 => Some('\u{2020}'),
        135 => Some('\u{2021}'),
        136 => Some('\u{02c6}'),
        137 => Some('\u{2030}'),
        138 => Some('\u{0160}'),
        139 => Some('\u{2039}'),
        140 => Some('\u{0152}'),
        142 => Some('\u{017d}'),
        145 => Some('\u{2018}'),
        146 => Some('\u{2019}'),
        147 => Some('\u{201c}'),
        148 => Some('\u{201d}'),
        149 => Some('\u{2022}'),
        150 => Some('\u{2013}'),
        151 => Some('\u{2014}'),
        152 => Some('\u{02dc}'),
        153 => Some('\u{2122}'),
        154 => Some('\u{0161}'),
        155 => Some('\u{203a}'),
        156 => Some('\u{0153}'),
        158 => Some('\u{017e}'),
        159 => Some('\u{0178}'),
        _ => None,
    };
    character.ok_or_else(|| DocsightError::UnsupportedFeature {
        feature: format!("undefined WinAnsi character code {byte}"),
    })
}

const MAX_CMAP_MAPPINGS: usize = 65_536;
const MAX_CMAP_TOKENS: usize = 262_144;

#[derive(Clone, Debug)]
enum CMapToken {
    Integer(usize),
    Hex(Vec<u8>),
    Keyword(String),
    ArrayStart,
    ArrayEnd,
}

struct ToUnicodeBuilder {
    buckets: [Vec<ToUnicodeEntry>; 4],
    arena: String,
    seen: FxHashSet<u64>,
}

impl ToUnicodeBuilder {
    fn new() -> Self {
        Self {
            buckets: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            arena: String::new(),
            seen: FxHashSet::default(),
        }
    }

    fn insert_utf16be(
        &mut self,
        code_len: usize,
        code: u32,
        target_bytes: &[u8],
    ) -> Result<(), DocsightError> {
        if !(1..=4).contains(&code_len) {
            return Err(malformed("ToUnicode source code has invalid width"));
        }
        let seen_key = ((code_len as u64) << 32) | u64::from(code);
        if self.seen.len() >= MAX_CMAP_MAPPINGS && !self.seen.contains(&seen_key) {
            return Err(DocsightError::ResourceLimit {
                resource: "ToUnicode CMap mappings".to_owned(),
                limit: MAX_CMAP_MAPPINGS as u64,
            });
        }
        if !self.seen.insert(seen_key) {
            return Err(malformed("ToUnicode CMap contains duplicate source codes"));
        }
        let target_offset =
            u32::try_from(self.arena.len()).map_err(|_| DocsightError::ResourceLimit {
                resource: "ToUnicode arena bytes".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
        decode_utf16be_into(target_bytes, &mut self.arena)?;
        let target_len =
            u32::try_from(self.arena.len() - target_offset as usize).map_err(|_| {
                DocsightError::ResourceLimit {
                    resource: "ToUnicode target bytes".to_owned(),
                    limit: u64::from(u32::MAX),
                }
            })?;
        self.buckets[code_len - 1].push(ToUnicodeEntry {
            code,
            target_offset,
            target_len,
        });
        Ok(())
    }

    fn finish(self) -> Result<ToUnicodeMap, DocsightError> {
        if self.seen.is_empty() {
            return Err(malformed("ToUnicode CMap has no supported mappings"));
        }
        let mut tables: SmallVec<[ToUnicodeTable; 2]> = SmallVec::new();
        for (width_minus_one, mut entries) in self.buckets.into_iter().enumerate().rev() {
            if entries.is_empty() {
                continue;
            }
            entries.sort_unstable_by_key(|entry| entry.code);
            tables.push(ToUnicodeTable {
                code_len: width_minus_one + 1,
                entries,
            });
        }
        let min_code_len = tables.last().map_or(1, |table| table.code_len);
        Ok(ToUnicodeMap {
            tables,
            arena: self.arena,
            min_code_len,
        })
    }
}

fn parse_to_unicode(bytes: &[u8]) -> Result<ToUnicodeMap, DocsightError> {
    let tokens = tokenize_cmap(bytes)?;
    let mut builder = ToUnicodeBuilder::new();
    let mut cursor = 0usize;
    while cursor < tokens.len() {
        match tokens.get(cursor) {
            Some(CMapToken::Keyword(keyword)) if keyword == "beginbfchar" => {
                let count = preceding_count(&tokens, cursor)?;
                cursor += 1;
                for _ in 0..count {
                    let source = cmap_hex(&tokens, cursor)?;
                    if source.is_empty() || source.len() > 4 {
                        return Err(malformed("ToUnicode source code has invalid width"));
                    }
                    let code = pack_code_be(source);
                    let target = cmap_hex(&tokens, cursor + 1)?;
                    builder.insert_utf16be(source.len(), code, target)?;
                    cursor += 2;
                }
            }
            Some(CMapToken::Keyword(keyword)) if keyword == "beginbfrange" => {
                let count = preceding_count(&tokens, cursor)?;
                cursor += 1;
                for _ in 0..count {
                    let start = cmap_hex(&tokens, cursor)?;
                    let end = cmap_hex(&tokens, cursor + 1)?;
                    cursor += 2;
                    let (code_len, start_value, end_value) = cmap_code_range_bounds(start, end)?;
                    match tokens.get(cursor) {
                        Some(CMapToken::Hex(target_start)) => {
                            let mut target = target_start.clone();
                            for value in start_value..=end_value {
                                builder.insert_utf16be(code_len, value as u32, &target)?;
                                if value < end_value {
                                    increment_big_endian(&mut target)?;
                                }
                            }
                            cursor += 1;
                        }
                        Some(CMapToken::ArrayStart) => {
                            cursor += 1;
                            for value in start_value..=end_value {
                                let target = cmap_hex(&tokens, cursor)?;
                                builder.insert_utf16be(code_len, value as u32, target)?;
                                cursor += 1;
                            }
                            if !matches!(tokens.get(cursor), Some(CMapToken::ArrayEnd)) {
                                return Err(malformed("ToUnicode bfrange array has wrong length"));
                            }
                            cursor += 1;
                        }
                        _ => return Err(malformed("invalid ToUnicode bfrange target")),
                    }
                }
            }
            _ => cursor += 1,
        }
    }
    builder.finish()
}

fn tokenize_cmap(bytes: &[u8]) -> Result<Vec<CMapToken>, DocsightError> {
    let mut tokens = Vec::new();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        match bytes[cursor] {
            byte if is_space(byte) => cursor += 1,
            b'%' => {
                while cursor < bytes.len() && !matches!(bytes[cursor], b'\r' | b'\n') {
                    cursor += 1;
                }
            }
            b'[' => {
                tokens.push(CMapToken::ArrayStart);
                cursor += 1;
            }
            b']' => {
                tokens.push(CMapToken::ArrayEnd);
                cursor += 1;
            }
            b'<' if bytes.get(cursor + 1) != Some(&b'<') => {
                cursor += 1;
                let mut digits = Vec::new();
                while cursor < bytes.len() && bytes[cursor] != b'>' {
                    if !is_space(bytes[cursor]) {
                        digits.push(bytes[cursor]);
                    }
                    cursor += 1;
                }
                if cursor == bytes.len() {
                    return Err(malformed("unterminated ToUnicode hex string"));
                }
                cursor += 1;
                tokens.push(CMapToken::Hex(decode_hex_digits(&digits)?));
            }
            b'<' | b'>' => {
                cursor += if bytes.get(cursor + 1) == Some(&bytes[cursor]) {
                    2
                } else {
                    1
                }
            }
            _ => {
                let start = cursor;
                while cursor < bytes.len()
                    && !is_space(bytes[cursor])
                    && !matches!(bytes[cursor], b'[' | b']' | b'<' | b'>' | b'%')
                {
                    cursor += 1;
                }
                let word = std::str::from_utf8(&bytes[start..cursor])
                    .map_err(|_| malformed("ToUnicode token is not ASCII"))?;
                match word.parse::<usize>() {
                    Ok(value) => tokens.push(CMapToken::Integer(value)),
                    Err(_) => tokens.push(CMapToken::Keyword(word.to_owned())),
                }
            }
        }
        if tokens.len() > MAX_CMAP_TOKENS {
            return Err(DocsightError::ResourceLimit {
                resource: "ToUnicode CMap tokens".to_owned(),
                limit: MAX_CMAP_TOKENS as u64,
            });
        }
    }
    Ok(tokens)
}

fn decode_hex_digits(digits: &[u8]) -> Result<Vec<u8>, DocsightError> {
    let mut bytes = Vec::with_capacity(digits.len().div_ceil(2));
    let mut pairs = digits.chunks_exact(2);
    for pair in &mut pairs {
        bytes.push(hex_digit(pair[0])? << 4 | hex_digit(pair[1])?);
    }
    if let Some(high) = pairs.remainder().first() {
        bytes.push(hex_digit(*high)? << 4);
    }
    Ok(bytes)
}

fn hex_digit(byte: u8) -> Result<u8, DocsightError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(malformed("ToUnicode hex string contains a non-hex digit")),
    }
}

fn preceding_count(tokens: &[CMapToken], cursor: usize) -> Result<usize, DocsightError> {
    match cursor.checked_sub(1).and_then(|index| tokens.get(index)) {
        Some(CMapToken::Integer(count)) if *count <= MAX_CMAP_MAPPINGS => Ok(*count),
        Some(CMapToken::Integer(_)) => Err(DocsightError::ResourceLimit {
            resource: "ToUnicode CMap mappings".to_owned(),
            limit: MAX_CMAP_MAPPINGS as u64,
        }),
        _ => Err(malformed("ToUnicode mapping block has no valid count")),
    }
}

fn cmap_hex(tokens: &[CMapToken], cursor: usize) -> Result<&[u8], DocsightError> {
    match tokens.get(cursor) {
        Some(CMapToken::Hex(value)) => Ok(value),
        _ => Err(malformed("ToUnicode mapping requires a hex string")),
    }
}

fn decode_utf16be_into(bytes: &[u8], out: &mut String) -> Result<(), DocsightError> {
    if bytes.is_empty() {
        return Ok(());
    }
    if !bytes.len().is_multiple_of(2) {
        return Err(malformed("ToUnicode target must be UTF-16BE"));
    }
    let units = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]));
    for decoded in std::char::decode_utf16(units) {
        out.push(decoded.map_err(|_| malformed("ToUnicode target is invalid UTF-16BE"))?);
    }
    Ok(())
}

fn cmap_code_range_bounds(start: &[u8], end: &[u8]) -> Result<(usize, u64, u64), DocsightError> {
    if start.is_empty() || start.len() != end.len() || start.len() > 4 {
        return Err(malformed("ToUnicode source range has invalid code widths"));
    }
    let start_value = big_endian_value(start);
    let end_value = big_endian_value(end);
    if end_value < start_value {
        return Err(malformed("ToUnicode source range is descending"));
    }
    let count = end_value - start_value + 1;
    if count > MAX_CMAP_MAPPINGS as u64 {
        return Err(DocsightError::ResourceLimit {
            resource: "ToUnicode CMap mappings".to_owned(),
            limit: MAX_CMAP_MAPPINGS as u64,
        });
    }
    Ok((start.len(), start_value, end_value))
}

fn big_endian_value(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0u64, |value, byte| value << 8 | u64::from(*byte))
}

fn increment_big_endian(bytes: &mut [u8]) -> Result<(), DocsightError> {
    for byte in bytes.iter_mut().rev() {
        let (value, overflow) = byte.overflowing_add(1);
        *byte = value;
        if !overflow {
            return Ok(());
        }
    }
    Err(malformed("ToUnicode destination range overflows"))
}

fn canonical_base_font(name: &str) -> &str {
    match name.split_once('+') {
        Some((tag, base))
            if tag.len() == 6 && tag.bytes().all(|byte| byte.is_ascii_uppercase()) =>
        {
            base
        }
        _ => name,
    }
}
