use crate::content::OutlineArena;
use docsight_core::{ByteLru, DocsightError, FxHashMap};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::BTreeMap;

pub const MAX_FONT_BYTES: usize = 16 * 1024 * 1024;
const MAX_GLYPH_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FontPoint {
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GlyphOutline {
    pub contours: Vec<Vec<FontPoint>>,
    pub advance: f32,
    pub units_per_em: f32,
}

pub(crate) fn glyph_outline_heap_bytes(outline: &GlyphOutline) -> usize {
    outline
        .contours
        .capacity()
        .saturating_mul(std::mem::size_of::<Vec<FontPoint>>())
        .saturating_add(outline.contours.iter().fold(0_usize, |total, contour| {
            total.saturating_add(
                contour
                    .capacity()
                    .saturating_mul(std::mem::size_of::<FontPoint>()),
            )
        }))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GlyphRef {
    pub outline: crate::content::OutlineId,
    pub advance: f32,
    pub units_per_em: f32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CmapRange {
    pub start_code: u32,
    pub end_code: u32,
    pub start_glyph: u16,
}

impl CmapRange {
    fn len(self) -> usize {
        self.end_code.saturating_sub(self.start_code) as usize + 1
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct CmapTable {
    ranges: Vec<CmapRange>,
}

impl CmapTable {
    pub(crate) fn get(&self, code: u32) -> Option<u16> {
        let index = self.ranges.partition_point(|range| range.end_code < code);
        let range = self.ranges.get(index)?;
        if code < range.start_code {
            return None;
        }
        let offset = code - range.start_code;
        u16::try_from(u32::from(range.start_glyph).checked_add(offset)?).ok()
    }

    pub(crate) fn byte_size(&self) -> usize {
        self.ranges
            .len()
            .saturating_mul(std::mem::size_of::<CmapRange>())
    }

    fn from_normalized_ranges(raw: Vec<CmapRange>) -> Self {
        let mut ranges: Vec<CmapRange> = Vec::with_capacity(raw.len());
        for range in raw {
            insert_cmap_range(&mut ranges, range);
        }
        Self { ranges }
    }

    fn iter_ranges(&self) -> &[CmapRange] {
        &self.ranges
    }
}

fn push_range_coalesced(
    ranges: &mut Vec<CmapRange>,
    start_code: u32,
    end_code: u32,
    start_glyph: u16,
) {
    if start_code > end_code || start_glyph == 0 {
        return;
    }
    if let Some(last) = ranges.last_mut()
        && last.end_code.checked_add(1) == Some(start_code)
    {
        let last_len = last.end_code - last.start_code + 1;
        if u32::from(last.start_glyph).checked_add(last_len) == Some(u32::from(start_glyph)) {
            last.end_code = end_code;
            return;
        }
    }
    ranges.push(CmapRange {
        start_code,
        end_code,
        start_glyph,
    });
}

fn insert_cmap_range(ranges: &mut Vec<CmapRange>, incoming: CmapRange) {
    if incoming.start_code > incoming.end_code || incoming.start_glyph == 0 {
        return;
    }
    if ranges
        .last()
        .is_none_or(|last| last.end_code < incoming.start_code)
    {
        push_range_coalesced(
            ranges,
            incoming.start_code,
            incoming.end_code,
            incoming.start_glyph,
        );
        return;
    }
    let start_idx = ranges.partition_point(|range| range.end_code < incoming.start_code);
    let end_idx = ranges.partition_point(|range| range.start_code <= incoming.end_code);
    let mut replacement: Vec<CmapRange> = Vec::with_capacity(end_idx - start_idx + 3);
    if let Some(first) = ranges.get(start_idx)
        && first.start_code < incoming.start_code
    {
        replacement.push(CmapRange {
            start_code: first.start_code,
            end_code: incoming.start_code - 1,
            start_glyph: first.start_glyph,
        });
    }
    replacement.push(incoming);
    if let Some(last) = end_idx.checked_sub(1).and_then(|idx| ranges.get(idx))
        && last.end_code > incoming.end_code
    {
        let skip = incoming.end_code - last.start_code + 1;
        if let Ok(shifted) = u16::try_from(u32::from(last.start_glyph) + skip) {
            replacement.push(CmapRange {
                start_code: incoming.end_code + 1,
                end_code: last.end_code,
                start_glyph: shifted,
            });
        }
    }
    ranges.splice(start_idx..end_idx, replacement);
}

#[derive(Clone, Debug)]
pub(crate) enum FontProgram {
    TrueType(Box<TrueTypeProgram>),
    OpenTypeCff(Box<OpenTypeCffProgram>),
    PostScript(Box<crate::postscript::PostScriptProgram>),
}

impl FontProgram {
    pub(crate) fn parse_with_limit(
        data: Vec<u8>,
        max_font_bytes: usize,
    ) -> Result<Self, DocsightError> {
        if data.len() > max_font_bytes {
            return Err(DocsightError::ResourceLimit {
                resource: "embedded font bytes".to_owned(),
                limit: max_font_bytes as u64,
            });
        }
        let table_map = tables(&data)?;
        if table_map.contains_key(b"CFF ") {
            OpenTypeCffProgram::parse_with_tables(data, &table_map)
                .map(|program| Self::OpenTypeCff(Box::new(program)))
        } else {
            TrueTypeProgram::parse_with_tables(data, &table_map)
                .map(|program| Self::TrueType(Box::new(program)))
        }
    }

    pub(crate) fn postscript_with_limit(
        data: Vec<u8>,
        cff: bool,
        encoding: Option<&crate::syntax::Value>,
        widths: Option<[f32; 256]>,
        max_font_bytes: usize,
    ) -> Result<Self, DocsightError> {
        crate::postscript::PostScriptProgram::parse_with_limit(
            data,
            cff,
            encoding,
            widths,
            max_font_bytes,
        )
        .map(|program| Self::PostScript(Box::new(program)))
    }

    pub(crate) fn unicode_for_glyph(&self, glyph: u16) -> Option<char> {
        match self {
            Self::TrueType(program) => program.unicode_for_glyph(glyph),
            Self::OpenTypeCff(program) => program.unicode_for_glyph(glyph),
            Self::PostScript(_) => None,
        }
    }

    pub(crate) fn has_glyph_unicode(&self) -> bool {
        match self {
            Self::TrueType(program) => program.has_glyph_unicode(),
            Self::OpenTypeCff(program) => program.has_glyph_unicode(),
            Self::PostScript(_) => false,
        }
    }

    pub(crate) fn sha256(&self) -> &str {
        match self {
            Self::TrueType(program) => program.sha256(),
            Self::OpenTypeCff(program) => program.sha256(),
            Self::PostScript(program) => program.sha256(),
        }
    }

    pub(crate) fn cache_size(&self) -> usize {
        match self {
            Self::TrueType(program) => program.cache_size(),
            Self::OpenTypeCff(program) => program.cache_size(),
            Self::PostScript(program) => program.cache_size(),
        }
    }

    pub(crate) fn trim_glyph_cache(&self, retain_fraction: f64) -> usize {
        match self {
            Self::TrueType(program) => program.trim_glyph_cache(retain_fraction),
            Self::OpenTypeCff(program) => program.trim_glyph_cache(retain_fraction),
            Self::PostScript(program) => program.trim_glyph_cache(retain_fraction),
        }
    }

    pub(crate) fn glyphs_for_identity_into(
        &self,
        bytes: &[u8],
        table: Option<&[u16]>,
        arena: &mut OutlineArena,
        out: &mut Vec<GlyphRef>,
    ) -> Result<(), DocsightError> {
        let font_id = arena.font_id(self.sha256())?;
        match self {
            Self::TrueType(program) => {
                program.glyphs_for_identity_into(bytes, table, font_id, arena, out)
            }
            Self::OpenTypeCff(program) => {
                program.glyphs_for_identity_into(bytes, table, font_id, arena, out)
            }
            Self::PostScript(program) => program.identity_into(bytes, table, font_id, arena, out),
        }
    }

    pub(crate) fn glyphs_for_cids_into(
        &self,
        cids: &[u16],
        table: Option<&[u16]>,
        arena: &mut OutlineArena,
        out: &mut Vec<GlyphRef>,
    ) -> Result<(), DocsightError> {
        let font_id = arena.font_id(self.sha256())?;
        match self {
            Self::TrueType(program) => {
                program.glyphs_for_cids_into(cids, table, font_id, arena, out)
            }
            Self::OpenTypeCff(program) => {
                program.glyphs_for_cids_into(cids, table, font_id, arena, out)
            }
            Self::PostScript(program) => {
                program.glyphs_for_cids_into(cids, table, font_id, arena, out)
            }
        }
    }

    pub(crate) fn glyphs_for_simple_text_into(
        &self,
        bytes: &[u8],
        text: &str,
        arena: &mut OutlineArena,
        out: &mut Vec<GlyphRef>,
    ) -> Result<(), DocsightError> {
        let font_id = arena.font_id(self.sha256())?;
        match self {
            Self::TrueType(program) => {
                program.glyphs_for_simple_text_into(bytes, text, font_id, arena, out)
            }
            Self::OpenTypeCff(program) => {
                program.glyphs_for_simple_text_into(bytes, text, font_id, arena, out)
            }
            Self::PostScript(program) => program.simple_into(bytes, font_id, arena, out),
        }
    }

    pub(crate) fn intrinsic_characters(&self) -> Option<[Option<char>; 256]> {
        match self {
            Self::TrueType(_) => None,
            Self::OpenTypeCff(program) => program.intrinsic_characters(),
            Self::PostScript(program) => Some(program.characters()),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OpenTypeCffProgram {
    data: Vec<u8>,
    sha256: String,
    units_per_em: u16,
    glyph_count: u16,
    hmetrics: u16,
    hmtx_offset: usize,
    cff: Box<crate::cff::CffTable>,
    cmap: CmapTable,
    code_cmap: CmapTable,
    code_first: bool,
    glyph_to_unicode: Vec<(u16, char)>,
    glyph_cache: RefCell<ByteLru<u16, GlyphOutline>>,
}

impl OpenTypeCffProgram {
    fn parse_with_tables(
        data: Vec<u8>,
        tables: &BTreeMap<[u8; 4], Table>,
    ) -> Result<Self, DocsightError> {
        let (head, _) = required_table(tables, b"head")?;
        let units_per_em = u16_at(&data, head + 18)?;
        if units_per_em == 0 {
            return Err(malformed("OpenType CFF units per em must be non-zero"));
        }
        let (maxp, _) = required_table(tables, b"maxp")?;
        let glyph_count = u16_at(&data, maxp + 4)?;
        if glyph_count == 0 {
            return Err(malformed("OpenType CFF font has no glyphs"));
        }
        let (hhea, _) = required_table(tables, b"hhea")?;
        let hmetrics = u16_at(&data, hhea + 34)?;
        if hmetrics == 0 || hmetrics > glyph_count {
            return Err(malformed("invalid OpenType CFF horizontal metrics count"));
        }
        let (hmtx, hmtx_len) = required_table(tables, b"hmtx")?;
        let minimum_hmtx = usize::from(hmetrics)
            .checked_mul(4)
            .ok_or_else(|| malformed("OpenType CFF horizontal metrics overflow"))?;
        if minimum_hmtx > hmtx_len {
            return Err(malformed(
                "OpenType CFF horizontal metrics table is truncated",
            ));
        }
        let (cff_offset, cff_len) = required_table(tables, b"CFF ")?;
        let cff_end = cff_offset
            .checked_add(cff_len)
            .ok_or_else(|| malformed("OpenType CFF table bounds overflow"))?;
        let cff_slice = data
            .get(cff_offset..cff_end)
            .ok_or_else(|| malformed("OpenType CFF table is truncated"))?;
        let cff_arc: std::sync::Arc<[u8]> = std::sync::Arc::from(cff_slice);
        let cff = crate::cff::CffTable::parse(cff_arc)
            .ok_or_else(|| malformed("invalid CFF table inside OpenType font"))?;
        let matrix = cff.matrix();
        if ![
            matrix.sx, matrix.sy, matrix.kx, matrix.ky, matrix.tx, matrix.ty,
        ]
        .iter()
        .all(|value| value.is_finite())
            || matrix.sx * matrix.sy - matrix.kx * matrix.ky == 0.0
        {
            return Err(malformed("OpenType CFF font matrix is invalid"));
        }
        let CharacterMap {
            unicode: cmap,
            codes: code_cmap,
            code_first,
        } = match tables.get(b"cmap") {
            Some(_) => parse_cmap(&data, tables)?,
            None => CharacterMap::default(),
        };
        let sha256 = Sha256::digest(&data)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self {
            data,
            sha256,
            units_per_em,
            glyph_count,
            hmetrics,
            hmtx_offset: hmtx,
            cff: Box::new(cff),
            glyph_to_unicode: invert_cmap(&cmap),
            glyph_cache: RefCell::new(ByteLru::new(usize::MAX)),
            cmap,
            code_cmap,
            code_first,
        })
    }

    fn unicode_for_glyph(&self, glyph: u16) -> Option<char> {
        self.glyph_to_unicode
            .binary_search_by_key(&glyph, |&(id, _)| id)
            .ok()
            .map(|index| self.glyph_to_unicode[index].1)
    }

    fn has_glyph_unicode(&self) -> bool {
        !self.glyph_to_unicode.is_empty()
    }

    fn sha256(&self) -> &str {
        &self.sha256
    }

    fn cache_size(&self) -> usize {
        let map_bytes = self
            .cmap
            .byte_size()
            .saturating_add(self.code_cmap.byte_size())
            .saturating_add(
                self.glyph_to_unicode
                    .len()
                    .saturating_mul(std::mem::size_of::<(u16, char)>()),
            );
        self.data
            .len()
            .saturating_add(self.sha256.len())
            .saturating_add(self.cff.metadata_cache_size())
            .saturating_add(map_bytes)
            .saturating_add(self.glyph_cache.borrow().current_bytes())
    }

    fn trim_glyph_cache(&self, retain_fraction: f64) -> usize {
        self.glyph_cache
            .borrow_mut()
            .trim_to_fraction(retain_fraction)
    }

    fn intrinsic_characters(&self) -> Option<[Option<char>; 256]> {
        if self.cff.is_cid() {
            return None;
        }
        let mut chars = [None; 256];
        let mut any = false;
        for code in 0..=u8::MAX {
            if let Some(glyph) = self.cff.glyph_index(code)
                && let Some(name) = self.cff.glyph_name(glyph)
                && let Some(ch) = crate::content::glyph_name_character(name)
            {
                chars[usize::from(code)] = Some(ch);
                any = true;
            }
        }
        any.then_some(chars)
    }

    fn advance(&self, glyph_id: u16) -> Result<f32, DocsightError> {
        let metric = usize::from(glyph_id.min(self.hmetrics - 1));
        let offset = self
            .hmtx_offset
            .checked_add(
                metric
                    .checked_mul(4)
                    .ok_or_else(|| malformed("OpenType CFF metric offset overflow"))?,
            )
            .ok_or_else(|| malformed("OpenType CFF metric offset overflow"))?;
        Ok(f32::from(u16_at(&self.data, offset)?))
    }

    fn glyph(&self, glyph_id: u16) -> Result<GlyphOutline, DocsightError> {
        if glyph_id >= self.glyph_count {
            return Err(DocsightError::MalformedDocument {
                message: format!("OpenType CFF glyph id {glyph_id} exceeds glyph count"),
            });
        }
        if let Some(cached) = self.glyph_cache.borrow_mut().get(&glyph_id).cloned() {
            return Ok(cached);
        }
        let advance = self.advance(glyph_id)?;
        let mut builder = crate::postscript::Contours::with_scale(
            self.cff.matrix(),
            f32::from(self.units_per_em),
        );
        self.cff
            .outline_and_width(glyph_id, &mut builder)
            .map_err(|error| {
                malformed(format!(
                    "OpenType CFF glyph {glyph_id} failed: {}",
                    error.message()
                ))
            })?;
        let outline = GlyphOutline {
            contours: builder.finish()?,
            advance,
            units_per_em: f32::from(self.units_per_em),
        };
        let entry_bytes = std::mem::size_of::<(u16, GlyphOutline)>()
            .saturating_add(glyph_outline_heap_bytes(&outline));
        let _ = self
            .glyph_cache
            .borrow_mut()
            .insert(glyph_id, outline.clone(), entry_bytes);
        Ok(outline)
    }

    fn glyph_for_char(&self, character: char) -> Result<u16, DocsightError> {
        self.cmap.get(character as u32).ok_or_else(|| {
            DocsightError::UnsupportedFeature {
                feature: format!(
                    "embedded OpenType CFF cmap has no character {character:?} and the text does not align with its byte codes"
                ),
            }
        })
    }

    fn glyph_id(&self, code: u32, character: Option<char>) -> Result<u16, DocsightError> {
        if self.code_first
            && let Some(glyph) = self
                .code_cmap
                .get(0xf000 | code)
                .or_else(|| self.code_cmap.get(code))
        {
            return Ok(glyph);
        }
        if let Some(character) = character
            && let Some(glyph) = self.cmap.get(character as u32)
        {
            return Ok(glyph);
        }
        if let Ok(byte) = u8::try_from(code)
            && let Some(glyph) = self.cff.glyph_index(byte)
        {
            return Ok(glyph);
        }
        Err(DocsightError::UnsupportedFeature {
            feature: match character {
                Some(character) => format!(
                    "embedded OpenType CFF font maps neither code {code} nor character {character:?}"
                ),
                None => format!("embedded OpenType CFF font has no code {code}"),
            },
        })
    }

    fn glyphs_for_identity_into(
        &self,
        bytes: &[u8],
        cid_to_gid: Option<&[u16]>,
        font_id: u32,
        arena: &mut OutlineArena,
        out: &mut Vec<GlyphRef>,
    ) -> Result<(), DocsightError> {
        if !bytes.len().is_multiple_of(2) {
            return Err(malformed(
                "Identity-H text requires two-byte character codes",
            ));
        }
        out.reserve(bytes.len() / 2);
        for code in bytes.chunks_exact(2) {
            let cid = u16::from_be_bytes([code[0], code[1]]);
            let glyph = self.resolve_cid_glyph(cid, cid_to_gid)?;
            out.push(arena.intern_font_glyph(font_id, u32::from(glyph), || self.glyph(glyph))?);
        }
        Ok(())
    }

    fn glyphs_for_cids_into(
        &self,
        cids: &[u16],
        cid_to_gid: Option<&[u16]>,
        font_id: u32,
        arena: &mut OutlineArena,
        out: &mut Vec<GlyphRef>,
    ) -> Result<(), DocsightError> {
        out.reserve(cids.len());
        for &cid in cids {
            let glyph = self.resolve_cid_glyph(cid, cid_to_gid)?;
            out.push(arena.intern_font_glyph(font_id, u32::from(glyph), || self.glyph(glyph))?);
        }
        Ok(())
    }

    fn resolve_cid_glyph(
        &self,
        cid: u16,
        cid_to_gid: Option<&[u16]>,
    ) -> Result<u16, DocsightError> {
        match cid_to_gid {
            Some(table) => table
                .get(usize::from(cid))
                .copied()
                .ok_or_else(|| malformed(format!("CIDToGIDMap has no entry for CID {cid}"))),
            None if self.cff.is_cid() => self
                .cff
                .glyph_index_by_cid(cid)
                .ok_or_else(|| malformed(format!("OpenType CFF font has no CID {cid}"))),
            None => Ok(cid),
        }
    }

    fn glyphs_for_simple_text_into(
        &self,
        bytes: &[u8],
        text: &str,
        font_id: u32,
        arena: &mut OutlineArena,
        out: &mut Vec<GlyphRef>,
    ) -> Result<(), DocsightError> {
        let characters: Vec<char> = text.chars().collect();
        let aligned = characters.len() == bytes.len();
        if !aligned && !self.code_first {
            out.reserve(characters.len());
            for character in characters {
                let glyph = self.glyph_for_char(character)?;
                out.push(arena.intern_font_glyph(font_id, u32::from(glyph), || self.glyph(glyph))?);
            }
            return Ok(());
        }
        out.reserve(bytes.len());
        for (index, code) in bytes.iter().enumerate() {
            let character = aligned.then(|| characters[index]);
            let glyph = self.glyph_id(u32::from(*code), character)?;
            out.push(arena.intern_font_glyph(font_id, u32::from(glyph), || self.glyph(glyph))?);
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TrueTypeProgram {
    data: Vec<u8>,
    sha256: String,
    units_per_em: u16,
    glyph_count: u16,
    hmetrics: u16,
    loca: Vec<u32>,
    glyf_offset: usize,
    hmtx_offset: usize,
    cmap: CmapTable,
    code_cmap: CmapTable,
    code_first: bool,
    glyph_to_unicode: Vec<(u16, char)>,
    glyph_cache: RefCell<ByteLru<u16, GlyphOutline>>,
}

impl TrueTypeProgram {
    #[cfg(test)]
    pub(crate) fn parse(data: Vec<u8>) -> Result<Self, DocsightError> {
        Self::parse_with_limit(data, MAX_FONT_BYTES)
    }

    #[cfg(test)]
    pub(crate) fn parse_with_limit(
        data: Vec<u8>,
        max_font_bytes: usize,
    ) -> Result<Self, DocsightError> {
        if data.len() > max_font_bytes {
            return Err(DocsightError::ResourceLimit {
                resource: "embedded TrueType font bytes".to_owned(),
                limit: max_font_bytes as u64,
            });
        }
        let table_map = tables(&data)?;
        Self::parse_with_tables(data, &table_map)
    }

    fn parse_with_tables(
        data: Vec<u8>,
        tables: &BTreeMap<[u8; 4], Table>,
    ) -> Result<Self, DocsightError> {
        let (head, _) = required_table(tables, b"head")?;
        let units_per_em = u16_at(&data, head + 18)?;
        if units_per_em == 0 {
            return Err(malformed("TrueType units per em must be non-zero"));
        }
        let index_to_loc_format = i16_at(&data, head + 50)?;
        if !matches!(index_to_loc_format, 0 | 1) {
            return Err(malformed("unsupported TrueType loca format"));
        }
        let (maxp, _) = required_table(tables, b"maxp")?;
        let glyph_count = u16_at(&data, maxp + 4)?;
        if glyph_count == 0 {
            return Err(malformed("TrueType font has no glyphs"));
        }
        let (hhea, _) = required_table(tables, b"hhea")?;
        let hmetrics = u16_at(&data, hhea + 34)?;
        if hmetrics == 0 || hmetrics > glyph_count {
            return Err(malformed("invalid TrueType horizontal metrics count"));
        }
        let (hmtx, hmtx_len) = required_table(tables, b"hmtx")?;
        let minimum_hmtx = usize::from(hmetrics)
            .checked_mul(4)
            .ok_or_else(|| malformed("TrueType horizontal metrics overflow"))?;
        if minimum_hmtx > hmtx_len {
            return Err(malformed("TrueType horizontal metrics table is truncated"));
        }
        let (glyf, glyf_len) = required_table(tables, b"glyf")?;
        let (loca_offset, loca_len) = required_table(tables, b"loca")?;
        let loca_item_size = if index_to_loc_format == 0 { 2 } else { 4 };
        let loca_count = usize::from(glyph_count)
            .checked_add(1)
            .ok_or_else(|| malformed("TrueType loca count overflow"))?;
        if loca_count
            .checked_mul(loca_item_size)
            .ok_or_else(|| malformed("TrueType loca size overflow"))?
            > loca_len
        {
            return Err(malformed("TrueType loca table is truncated"));
        }
        let mut loca = Vec::with_capacity(loca_count);
        for index in 0..loca_count {
            let offset = loca_offset
                .checked_add(
                    index
                        .checked_mul(loca_item_size)
                        .ok_or_else(|| malformed("TrueType loca offset overflow"))?,
                )
                .ok_or_else(|| malformed("TrueType loca offset overflow"))?;
            let value = if index_to_loc_format == 0 {
                u32::from(u16_at(&data, offset)?) * 2
            } else {
                u32_at(&data, offset)?
            };
            if value as usize > glyf_len {
                return Err(malformed("TrueType loca entry exceeds glyf table"));
            }
            if let Some(previous) = loca.last()
                && value < *previous
            {
                return Err(malformed("TrueType loca entries are not ordered"));
            }
            loca.push(value);
        }
        let CharacterMap {
            unicode: cmap,
            codes: code_cmap,
            code_first,
        } = match tables.get(b"cmap") {
            Some(_) => parse_cmap(&data, tables)?,
            None => CharacterMap::default(),
        };
        let sha256 = Sha256::digest(&data)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self {
            data,
            sha256,
            units_per_em,
            glyph_count,
            hmetrics,
            loca,
            glyf_offset: glyf,
            hmtx_offset: hmtx,
            glyph_to_unicode: invert_cmap(&cmap),
            glyph_cache: RefCell::new(ByteLru::new(usize::MAX)),
            cmap,
            code_cmap,
            code_first,
        })
    }

    pub(crate) fn unicode_for_glyph(&self, glyph: u16) -> Option<char> {
        self.glyph_to_unicode
            .binary_search_by_key(&glyph, |&(id, _)| id)
            .ok()
            .map(|index| self.glyph_to_unicode[index].1)
    }

    pub(crate) fn has_glyph_unicode(&self) -> bool {
        !self.glyph_to_unicode.is_empty()
    }

    pub(crate) fn sha256(&self) -> &str {
        &self.sha256
    }

    pub(crate) fn cache_size(&self) -> usize {
        let map_bytes = self
            .cmap
            .byte_size()
            .saturating_add(self.code_cmap.byte_size())
            .saturating_add(
                self.glyph_to_unicode
                    .len()
                    .saturating_mul(std::mem::size_of::<(u16, char)>()),
            );
        let cached_outlines = self.glyph_cache.borrow().current_bytes();
        self.data
            .len()
            .saturating_add(self.sha256.len())
            .saturating_add(self.loca.len().saturating_mul(std::mem::size_of::<u32>()))
            .saturating_add(map_bytes)
            .saturating_add(cached_outlines)
    }

    pub(crate) fn trim_glyph_cache(&self, retain_fraction: f64) -> usize {
        self.glyph_cache
            .borrow_mut()
            .trim_to_fraction(retain_fraction)
    }

    pub(crate) fn glyph_for_char(&self, character: char) -> Result<u16, DocsightError> {
        self.cmap.get(character as u32).ok_or_else(|| {
            DocsightError::UnsupportedFeature {
                feature: format!(
                    "embedded TrueType cmap has no character {character:?} and the text does not align with its byte codes"
                ),
            }
        })
    }

    pub(crate) fn glyph(&self, glyph_id: u16) -> Result<GlyphOutline, DocsightError> {
        if glyph_id >= self.glyph_count {
            return Err(DocsightError::MalformedDocument {
                message: format!("TrueType glyph id {glyph_id} exceeds glyph count"),
            });
        }
        if let Some(cached) = self.glyph_cache.borrow_mut().get(&glyph_id).cloned() {
            return Ok(cached);
        }
        let advance = self.advance(glyph_id)?;
        let index = usize::from(glyph_id);
        let start = self.loca[index] as usize;
        let end = self.loca[index + 1] as usize;
        let glyph = self
            .data
            .get(self.glyf_offset + start..self.glyf_offset + end)
            .ok_or_else(|| malformed("TrueType glyph data is outside glyf table"))?;
        let contours = self.contours(glyph, 0)?;
        let outline = GlyphOutline {
            contours,
            advance,
            units_per_em: f32::from(self.units_per_em),
        };
        let entry_bytes = std::mem::size_of::<(u16, GlyphOutline)>()
            .saturating_add(glyph_outline_heap_bytes(&outline));
        let _ = self
            .glyph_cache
            .borrow_mut()
            .insert(glyph_id, outline.clone(), entry_bytes);
        Ok(outline)
    }

    pub(crate) fn glyphs_for_identity_into(
        &self,
        bytes: &[u8],
        cid_to_gid: Option<&[u16]>,
        font_id: u32,
        arena: &mut OutlineArena,
        out: &mut Vec<GlyphRef>,
    ) -> Result<(), DocsightError> {
        if !bytes.len().is_multiple_of(2) {
            return Err(malformed(
                "Identity-H text requires two-byte character codes",
            ));
        }
        out.reserve(bytes.len() / 2);
        for code in bytes.chunks_exact(2) {
            let cid = u16::from_be_bytes([code[0], code[1]]);
            let glyph = match cid_to_gid {
                Some(table) => table
                    .get(usize::from(cid))
                    .copied()
                    .ok_or_else(|| malformed(format!("CIDToGIDMap has no entry for CID {cid}")))?,
                None => cid,
            };
            out.push(arena.intern_font_glyph(font_id, u32::from(glyph), || self.glyph(glyph))?);
        }
        Ok(())
    }

    pub(crate) fn glyphs_for_cids_into(
        &self,
        cids: &[u16],
        cid_to_gid: Option<&[u16]>,
        font_id: u32,
        arena: &mut OutlineArena,
        out: &mut Vec<GlyphRef>,
    ) -> Result<(), DocsightError> {
        out.reserve(cids.len());
        for &cid in cids {
            let glyph = match cid_to_gid {
                Some(table) => table
                    .get(usize::from(cid))
                    .copied()
                    .ok_or_else(|| malformed(format!("CIDToGIDMap has no entry for CID {cid}")))?,
                None => cid,
            };
            out.push(arena.intern_font_glyph(font_id, u32::from(glyph), || self.glyph(glyph))?);
        }
        Ok(())
    }

    pub(crate) fn glyphs_for_simple_text_into(
        &self,
        bytes: &[u8],
        text: &str,
        font_id: u32,
        arena: &mut OutlineArena,
        out: &mut Vec<GlyphRef>,
    ) -> Result<(), DocsightError> {
        let characters: Vec<char> = text.chars().collect();
        let aligned = characters.len() == bytes.len();
        if !aligned && !self.code_first {
            out.reserve(characters.len());
            for character in characters {
                let glyph = self.glyph_for_char(character)?;
                out.push(arena.intern_font_glyph(font_id, u32::from(glyph), || self.glyph(glyph))?);
            }
            return Ok(());
        }
        out.reserve(bytes.len());
        for (index, code) in bytes.iter().enumerate() {
            let character = aligned.then(|| characters[index]);
            let glyph = self.glyph_id(u32::from(*code), character)?;
            out.push(arena.intern_font_glyph(font_id, u32::from(glyph), || self.glyph(glyph))?);
        }
        Ok(())
    }

    fn glyph_id(&self, code: u32, character: Option<char>) -> Result<u16, DocsightError> {
        if self.code_first
            && let Some(glyph) = self
                .code_cmap
                .get(0xf000 | code)
                .or_else(|| self.code_cmap.get(code))
        {
            return Ok(glyph);
        }
        if let Some(character) = character
            && let Some(glyph) = self.cmap.get(character as u32)
        {
            return Ok(glyph);
        }
        Err(DocsightError::UnsupportedFeature {
            feature: match character {
                Some(character) => format!(
                    "embedded TrueType cmap maps neither code {code} nor character {character:?}"
                ),
                None => format!("embedded TrueType cmap has no code {code}"),
            },
        })
    }

    fn advance(&self, glyph_id: u16) -> Result<f32, DocsightError> {
        let metric = usize::from(glyph_id.min(self.hmetrics - 1));
        let offset = self
            .hmtx_offset
            .checked_add(
                metric
                    .checked_mul(4)
                    .ok_or_else(|| malformed("TrueType metric offset overflow"))?,
            )
            .ok_or_else(|| malformed("TrueType metric offset overflow"))?;
        Ok(f32::from(u16_at(&self.data, offset)?))
    }

    fn contours(&self, glyph: &[u8], depth: usize) -> Result<Vec<Vec<FontPoint>>, DocsightError> {
        if glyph.is_empty() {
            return Ok(Vec::new());
        }
        if depth > MAX_GLYPH_DEPTH {
            return Err(DocsightError::ResourceLimit {
                resource: "TrueType composite glyph depth".to_owned(),
                limit: MAX_GLYPH_DEPTH as u64,
            });
        }
        let number_of_contours = i16_at(glyph, 0)?;
        if number_of_contours >= 0 {
            return simple_contours(
                glyph,
                usize::try_from(number_of_contours)
                    .map_err(|_| malformed("TrueType contour count overflow"))?,
            );
        }
        composite_contours(self, glyph, depth + 1)
    }
}

#[derive(Clone, Copy)]
struct Table {
    offset: usize,
    length: usize,
}

fn sfnt_directory(data: &[u8]) -> Result<usize, DocsightError> {
    if data.len() < 12 {
        return Err(DocsightError::UnsupportedFeature {
            feature: "embedded font is not a TrueType sfnt".to_owned(),
        });
    }
    match &data[0..4] {
        b"\x00\x01\x00\x00" | b"true" | b"ttcf" | b"OTTO" => {}
        _ => {
            return Err(DocsightError::UnsupportedFeature {
                feature: "embedded font is not a TrueType sfnt".to_owned(),
            });
        }
    }
    if &data[0..4] != b"ttcf" {
        return Ok(0);
    }
    let fonts = u32_at(data, 8)?;
    if fonts == 0 {
        return Err(malformed("TrueType collection declares no fonts"));
    }
    let offset = usize::try_from(u32_at(data, 12)?)
        .map_err(|_| malformed("TrueType collection offset overflow"))?;
    if offset.checked_add(12).is_none_or(|end| end > data.len()) {
        return Err(malformed("TrueType collection offset is out of range"));
    }
    Ok(offset)
}

fn tables(data: &[u8]) -> Result<BTreeMap<[u8; 4], Table>, DocsightError> {
    let base = sfnt_directory(data)?;
    let count = usize::from(u16_at(data, base + 4)?);
    let directory_len = count
        .checked_mul(16)
        .and_then(|value| value.checked_add(12))
        .and_then(|value| value.checked_add(base))
        .ok_or_else(|| malformed("TrueType table directory overflow"))?;
    if directory_len > data.len() {
        return Err(malformed("TrueType table directory is truncated"));
    }
    let mut result = BTreeMap::new();
    for index in 0..count {
        let offset = base + 12 + index * 16;
        let tag = [
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ];
        let table_offset = usize::try_from(u32_at(data, offset + 8)?)
            .map_err(|_| malformed("TrueType table offset overflow"))?;
        let length = usize::try_from(u32_at(data, offset + 12)?)
            .map_err(|_| malformed("TrueType table length overflow"))?;
        let end = table_offset
            .checked_add(length)
            .ok_or_else(|| malformed("TrueType table bounds overflow"))?;
        if end > data.len() {
            return Err(malformed("TrueType table exceeds embedded font"));
        }
        if result
            .insert(
                tag,
                Table {
                    offset: table_offset,
                    length,
                },
            )
            .is_some()
        {
            return Err(malformed(
                "TrueType table directory contains duplicate tags",
            ));
        }
    }
    Ok(result)
}

fn required_table(
    tables: &BTreeMap<[u8; 4], Table>,
    tag: &[u8; 4],
) -> Result<(usize, usize), DocsightError> {
    let table = tables.get(tag).ok_or_else(|| {
        malformed(format!(
            "embedded TrueType font has no {} table",
            String::from_utf8_lossy(tag)
        ))
    })?;
    Ok((table.offset, table.length))
}

#[derive(Default)]
struct CharacterMap {
    unicode: CmapTable,
    codes: CmapTable,
    code_first: bool,
}

fn parse_cmap(
    data: &[u8],
    tables: &BTreeMap<[u8; 4], Table>,
) -> Result<CharacterMap, DocsightError> {
    let (offset, length) = required_table(tables, b"cmap")?;
    if length < 4 {
        return Err(malformed("TrueType cmap table is truncated"));
    }
    let records = usize::from(u16_at(data, offset + 2)?);
    let record_end = offset
        .checked_add(4)
        .and_then(|value| value.checked_add(records.checked_mul(8)?))
        .ok_or_else(|| malformed("TrueType cmap records overflow"))?;
    if record_end > offset + length {
        return Err(malformed("TrueType cmap records are truncated"));
    }
    let mut selected = None;
    for index in 0..records {
        let record = offset + 4 + index * 8;
        let platform = u16_at(data, record)?;
        let encoding = u16_at(data, record + 2)?;
        let subtable_offset = usize::try_from(u32_at(data, record + 4)?)
            .map_err(|_| malformed("TrueType cmap offset overflow"))?;
        let absolute = offset
            .checked_add(subtable_offset)
            .ok_or_else(|| malformed("TrueType cmap offset overflow"))?;
        let format = u16_at(data, absolute)?;
        let rank = match (platform, encoding, format) {
            (3, 10, 12) => 0,
            (0, _, 12) => 1,
            (3, 1, 4) => 2,
            (0, _, 4) => 3,
            (3, 0, 4) => 4,
            (1, 0, 6) => 5,
            (1, 0, 0) => 6,
            _ => continue,
        };
        if selected.map(|(old, _, _, _)| rank < old).unwrap_or(true) {
            selected = Some((rank, absolute, platform, encoding));
        }
    }
    let (_, offset, platform, encoding) =
        selected.ok_or_else(|| DocsightError::UnsupportedFeature {
            feature: "embedded TrueType font has no supported cmap".to_owned(),
        })?;
    let raw = match u16_at(data, offset)? {
        0 => parse_cmap0(data, offset)?,
        4 => parse_cmap4(data, offset)?,
        6 => parse_cmap6(data, offset)?,
        12 => parse_cmap12(data, offset)?,
        _ => {
            return Err(DocsightError::UnsupportedFeature {
                feature: "embedded TrueType cmap format".to_owned(),
            });
        }
    };
    Ok(CharacterMap {
        unicode: recode_cmap(raw.clone(), platform, encoding),
        codes: raw,
        code_first: matches!(platform, 1) || matches!((platform, encoding), (3, 0)),
    })
}

const MAC_ROMAN_HIGH: [char; 128] = [
    '\u{c4}', '\u{c5}', '\u{c7}', '\u{c9}', '\u{d1}', '\u{d6}', '\u{dc}', '\u{e1}', '\u{e0}',
    '\u{e2}', '\u{e4}', '\u{e3}', '\u{e5}', '\u{e7}', '\u{e9}', '\u{e8}', '\u{ea}', '\u{eb}',
    '\u{ed}', '\u{ec}', '\u{ee}', '\u{ef}', '\u{f1}', '\u{f3}', '\u{f2}', '\u{f4}', '\u{f6}',
    '\u{f5}', '\u{fa}', '\u{f9}', '\u{fb}', '\u{fc}', '\u{2020}', '\u{b0}', '\u{a2}', '\u{a3}',
    '\u{a7}', '\u{2022}', '\u{b6}', '\u{df}', '\u{ae}', '\u{a9}', '\u{2122}', '\u{b4}', '\u{a8}',
    '\u{2260}', '\u{c6}', '\u{d8}', '\u{221e}', '\u{b1}', '\u{2264}', '\u{2265}', '\u{a5}',
    '\u{b5}', '\u{2202}', '\u{2211}', '\u{220f}', '\u{3c0}', '\u{222b}', '\u{aa}', '\u{ba}',
    '\u{3a9}', '\u{e6}', '\u{f8}', '\u{bf}', '\u{a1}', '\u{ac}', '\u{221a}', '\u{192}', '\u{2248}',
    '\u{2206}', '\u{ab}', '\u{bb}', '\u{2026}', '\u{a0}', '\u{c0}', '\u{c3}', '\u{d5}', '\u{152}',
    '\u{153}', '\u{2013}', '\u{2014}', '\u{201c}', '\u{201d}', '\u{2018}', '\u{2019}', '\u{f7}',
    '\u{25ca}', '\u{ff}', '\u{178}', '\u{2044}', '\u{20ac}', '\u{2039}', '\u{203a}', '\u{fb01}',
    '\u{fb02}', '\u{2021}', '\u{b7}', '\u{201a}', '\u{201e}', '\u{2030}', '\u{c2}', '\u{ca}',
    '\u{c1}', '\u{cb}', '\u{c8}', '\u{cd}', '\u{ce}', '\u{cf}', '\u{cc}', '\u{d3}', '\u{d4}',
    '\u{f8ff}', '\u{d2}', '\u{da}', '\u{db}', '\u{d9}', '\u{131}', '\u{2c6}', '\u{2dc}', '\u{af}',
    '\u{2d8}', '\u{2d9}', '\u{2da}', '\u{b8}', '\u{2dd}', '\u{2db}', '\u{2c7}',
];

pub(crate) fn mac_roman_high(byte: u8) -> Option<char> {
    (byte >= 0x80).then(|| MAC_ROMAN_HIGH[usize::from(byte - 0x80)])
}

fn invert_cmap(cmap: &CmapTable) -> Vec<(u16, char)> {
    let mut inverted: FxHashMap<u16, char> = FxHashMap::default();
    for range in cmap.iter_ranges() {
        for offset in 0..range.len() {
            let code = range.start_code + offset as u32;
            let Some(character) = char::from_u32(code) else {
                continue;
            };
            let Ok(glyph) = u16::try_from(u32::from(range.start_glyph) + offset as u32) else {
                continue;
            };
            inverted
                .entry(glyph)
                .and_modify(|existing| {
                    if character < *existing {
                        *existing = character;
                    }
                })
                .or_insert(character);
        }
    }
    let mut entries: Vec<(u16, char)> = inverted.into_iter().collect();
    entries.sort_unstable_by_key(|&(glyph, _)| glyph);
    entries
}

fn recode_cmap(raw: CmapTable, platform: u16, encoding: u16) -> CmapTable {
    match (platform, encoding) {
        (1, _) => {
            let mut ranges = Vec::new();
            for range in raw.iter_ranges() {
                for offset in 0..range.len() {
                    let raw_code = range.start_code + offset as u32;
                    let Ok(glyph) = u16::try_from(u32::from(range.start_glyph) + offset as u32)
                    else {
                        continue;
                    };
                    let mapped_code = match u8::try_from(raw_code) {
                        Ok(byte) if byte >= 0x80 => MAC_ROMAN_HIGH[usize::from(byte - 0x80)] as u32,
                        _ => raw_code,
                    };
                    insert_cmap_range(
                        &mut ranges,
                        CmapRange {
                            start_code: mapped_code,
                            end_code: mapped_code,
                            start_glyph: glyph,
                        },
                    );
                }
            }
            CmapTable { ranges }
        }
        (3, 0) => {
            let mut ranges = raw.ranges.clone();
            for range in raw.iter_ranges() {
                let low = range.start_code.max(0xf000);
                let high = range.end_code.min(0xf0ff);
                if low > high {
                    continue;
                }
                for code in low..=high {
                    let shifted = code - 0xf000;
                    if raw.get(shifted).is_some() {
                        continue;
                    }
                    let offset = code - range.start_code;
                    if let Ok(glyph) = u16::try_from(u32::from(range.start_glyph) + offset) {
                        insert_cmap_range(
                            &mut ranges,
                            CmapRange {
                                start_code: shifted,
                                end_code: shifted,
                                start_glyph: glyph,
                            },
                        );
                    }
                }
            }
            CmapTable { ranges }
        }
        _ => raw,
    }
}

fn parse_cmap0(data: &[u8], offset: usize) -> Result<CmapTable, DocsightError> {
    let end = offset
        .checked_add(262)
        .ok_or_else(|| malformed("TrueType cmap format 0 overflow"))?;
    if end > data.len() {
        return Err(malformed("TrueType cmap format 0 table is truncated"));
    }
    let mut ranges = Vec::new();
    for code in 0_u32..256 {
        let glyph = u16::from(data[offset + 6 + code as usize]);
        if glyph != 0 {
            push_range_coalesced(&mut ranges, code, code, glyph);
        }
    }
    Ok(CmapTable { ranges })
}

fn parse_cmap6(data: &[u8], offset: usize) -> Result<CmapTable, DocsightError> {
    let first = u32::from(u16_at(data, offset + 6)?);
    let count = usize::from(u16_at(data, offset + 8)?);
    let end = offset
        .checked_add(10)
        .and_then(|value| {
            count
                .checked_mul(2)
                .and_then(|size| value.checked_add(size))
        })
        .ok_or_else(|| malformed("TrueType cmap format 6 overflow"))?;
    if end > data.len() {
        return Err(malformed("TrueType cmap format 6 table is truncated"));
    }
    let mut ranges = Vec::new();
    for index in 0..count {
        let glyph = u16_at(data, offset + 10 + index * 2)?;
        if glyph == 0 {
            continue;
        }
        let code = first
            .checked_add(index as u32)
            .ok_or_else(|| malformed("TrueType cmap format 6 code overflow"))?;
        push_range_coalesced(&mut ranges, code, code, glyph);
    }
    Ok(CmapTable { ranges })
}

fn parse_cmap4(data: &[u8], offset: usize) -> Result<CmapTable, DocsightError> {
    let length = usize::from(u16_at(data, offset + 2)?);
    let end = offset
        .checked_add(length)
        .ok_or_else(|| malformed("TrueType cmap format 4 overflow"))?;
    if end > data.len() || length < 16 {
        return Err(malformed("TrueType cmap format 4 is truncated"));
    }
    let segment_count = usize::from(u16_at(data, offset + 6)?) / 2;
    let end_codes = offset + 14;
    let start_codes = end_codes + segment_count * 2 + 2;
    let deltas = start_codes + segment_count * 2;
    let ranges_offset = deltas + segment_count * 2;
    if ranges_offset + segment_count * 2 > end {
        return Err(malformed("TrueType cmap format 4 arrays are truncated"));
    }
    let mut raw_ranges = Vec::new();
    for index in 0..segment_count {
        let start = u32::from(u16_at(data, start_codes + index * 2)?);
        let finish = u32::from(u16_at(data, end_codes + index * 2)?);
        if finish < start {
            return Err(malformed("TrueType cmap format 4 range is reversed"));
        }
        if finish == 0xffff {
            continue;
        }
        let delta = i32::from(i16_at(data, deltas + index * 2)?);
        let range_offset = u32::from(u16_at(data, ranges_offset + index * 2)?);
        if range_offset == 0 {
            let first_glyph = ((start as i32 + delta) & 0xffff) as u32;
            let span = finish - start + 1;
            let before_wrap = (0x1_0000_u32 - first_glyph).min(span);
            if first_glyph == 0 {
                if before_wrap > 1 {
                    push_range_coalesced(&mut raw_ranges, start + 1, start + before_wrap - 1, 1);
                }
            } else {
                push_range_coalesced(
                    &mut raw_ranges,
                    start,
                    start + before_wrap - 1,
                    first_glyph as u16,
                );
            }
            if before_wrap < span {
                let remaining = span - before_wrap;
                if remaining > 1 {
                    push_range_coalesced(&mut raw_ranges, start + before_wrap + 1, finish, 1);
                }
            }
        } else {
            for code in start..=finish {
                let location = ranges_offset
                    .checked_add(index * 2)
                    .and_then(|value| value.checked_add(range_offset as usize))
                    .and_then(|value| value.checked_add((code - start) as usize * 2))
                    .ok_or_else(|| malformed("TrueType cmap glyph offset overflow"))?;
                if location + 2 > end {
                    return Err(malformed("TrueType cmap glyph offset exceeds table"));
                }
                let glyph = u16_at(data, location)?;
                let mapped = if glyph == 0 {
                    0
                } else {
                    ((i32::from(glyph) + delta) & 0xffff) as u16
                };
                if mapped != 0 {
                    push_range_coalesced(&mut raw_ranges, code, code, mapped);
                }
            }
        }
    }
    Ok(CmapTable::from_normalized_ranges(raw_ranges))
}

fn parse_cmap12(data: &[u8], offset: usize) -> Result<CmapTable, DocsightError> {
    let length = usize::try_from(u32_at(data, offset + 4)?)
        .map_err(|_| malformed("TrueType cmap format 12 length overflow"))?;
    let end = offset
        .checked_add(length)
        .ok_or_else(|| malformed("TrueType cmap format 12 overflow"))?;
    let groups = usize::try_from(u32_at(data, offset + 12)?)
        .map_err(|_| malformed("TrueType cmap group count overflow"))?;
    if end > data.len()
        || 16usize
            .checked_add(
                groups
                    .checked_mul(12)
                    .ok_or_else(|| malformed("TrueType cmap groups overflow"))?,
            )
            .ok_or_else(|| malformed("TrueType cmap groups overflow"))?
            > length
    {
        return Err(malformed("TrueType cmap format 12 is truncated"));
    }
    let mut raw_ranges = Vec::with_capacity(groups);
    for index in 0..groups {
        let item = offset + 16 + index * 12;
        let start = u32_at(data, item)?;
        let finish = u32_at(data, item + 4)?;
        if finish < start {
            return Err(malformed("TrueType cmap format 12 range is invalid"));
        }
        let glyph_start = u32_at(data, item + 8)?;
        let max_offset = finish - start;
        let _ = glyph_start
            .checked_add(max_offset)
            .ok_or_else(|| malformed("TrueType cmap glyph id overflow"))?;
        let mut range_start = start;
        let mut mapped_start = glyph_start;
        if mapped_start == 0 {
            if range_start == finish {
                continue;
            }
            range_start += 1;
            mapped_start = 1;
        }
        if mapped_start > u32::from(u16::MAX) {
            continue;
        }
        let max_allowed = u32::from(u16::MAX) - mapped_start;
        let effective_end = range_start + (finish - range_start).min(max_allowed);
        push_range_coalesced(
            &mut raw_ranges,
            range_start,
            effective_end,
            mapped_start as u16,
        );
    }
    Ok(CmapTable::from_normalized_ranges(raw_ranges))
}

fn simple_contours(
    data: &[u8],
    contour_count: usize,
) -> Result<Vec<Vec<FontPoint>>, DocsightError> {
    if contour_count == 0 {
        return Ok(Vec::new());
    }
    let endpoints_end = 10usize
        .checked_add(
            contour_count
                .checked_mul(2)
                .ok_or_else(|| malformed("TrueType contour endpoints overflow"))?,
        )
        .ok_or_else(|| malformed("TrueType contour endpoints overflow"))?;
    if endpoints_end + 2 > data.len() {
        return Err(malformed("TrueType glyph contour endpoints are truncated"));
    }
    let mut endpoints = Vec::with_capacity(contour_count);
    for index in 0..contour_count {
        endpoints.push(usize::from(u16_at(data, 10 + index * 2)?));
    }
    let point_count = endpoints
        .last()
        .copied()
        .ok_or_else(|| malformed("TrueType glyph has no contour endpoint"))?
        .checked_add(1)
        .ok_or_else(|| malformed("TrueType point count overflow"))?;
    let instruction_length = usize::from(u16_at(data, endpoints_end)?);
    let mut cursor = endpoints_end + 2;
    cursor = cursor
        .checked_add(instruction_length)
        .ok_or_else(|| malformed("TrueType instructions overflow"))?;
    if cursor > data.len() {
        return Err(malformed("TrueType glyph instructions are truncated"));
    }
    let mut flags = Vec::with_capacity(point_count);
    while flags.len() < point_count {
        let flag = *data
            .get(cursor)
            .ok_or_else(|| malformed("TrueType glyph flags are truncated"))?;
        cursor += 1;
        flags.push(flag);
        if flag & 8 != 0 {
            let repeat = usize::from(
                *data
                    .get(cursor)
                    .ok_or_else(|| malformed("TrueType glyph flag repeat is truncated"))?,
            );
            cursor += 1;
            if flags
                .len()
                .checked_add(repeat)
                .ok_or_else(|| malformed("TrueType glyph flag count overflow"))?
                > point_count
            {
                return Err(malformed("TrueType glyph flag repeat exceeds point count"));
            }
            flags.extend(std::iter::repeat_n(flag, repeat));
        }
    }
    let mut x = Vec::with_capacity(point_count);
    let mut current = 0i32;
    for flag in &flags {
        let delta = if flag & 2 != 0 {
            let value = i32::from(
                *data
                    .get(cursor)
                    .ok_or_else(|| malformed("TrueType x coordinate is truncated"))?,
            );
            cursor += 1;
            if flag & 16 != 0 { value } else { -value }
        } else if flag & 16 != 0 {
            0
        } else {
            let value = i16_at(data, cursor)?;
            cursor += 2;
            i32::from(value)
        };
        current = current
            .checked_add(delta)
            .ok_or_else(|| malformed("TrueType x coordinate overflow"))?;
        x.push(current as f32);
    }
    let mut y = Vec::with_capacity(point_count);
    let mut current = 0i32;
    for flag in &flags {
        let delta = if flag & 4 != 0 {
            let value = i32::from(
                *data
                    .get(cursor)
                    .ok_or_else(|| malformed("TrueType y coordinate is truncated"))?,
            );
            cursor += 1;
            if flag & 32 != 0 { value } else { -value }
        } else if flag & 32 != 0 {
            0
        } else {
            let value = i16_at(data, cursor)?;
            cursor += 2;
            i32::from(value)
        };
        current = current
            .checked_add(delta)
            .ok_or_else(|| malformed("TrueType y coordinate overflow"))?;
        y.push(current as f32);
    }
    let mut contours = Vec::with_capacity(contour_count);
    let mut start = 0usize;
    for end in endpoints {
        if end < start || end >= point_count {
            return Err(malformed("TrueType contour endpoint is invalid"));
        }
        let points = (start..=end)
            .map(|index| RawPoint {
                point: FontPoint {
                    x: x[index],
                    y: y[index],
                },
                on_curve: flags[index] & 1 != 0,
            })
            .collect::<Vec<_>>();
        contours.push(contour_polygon(&points));
        start = end + 1;
    }
    Ok(contours)
}

#[derive(Clone, Copy)]
struct RawPoint {
    point: FontPoint,
    on_curve: bool,
}

fn contour_polygon(points: &[RawPoint]) -> Vec<FontPoint> {
    if points.is_empty() {
        return Vec::new();
    }
    let start = if points[0].on_curve {
        points[0].point
    } else if points[points.len() - 1].on_curve {
        points[points.len() - 1].point
    } else {
        midpoint(points[points.len() - 1].point, points[0].point)
    };
    let mut polygon = vec![start];
    let mut current = start;
    let mut index = 0usize;
    while index < points.len() {
        let point = points[index];
        if point.on_curve {
            if point.point != current {
                polygon.push(point.point);
            }
            current = point.point;
            index += 1;
        } else {
            let next = points[(index + 1) % points.len()];
            let end = if next.on_curve {
                index += 2;
                next.point
            } else {
                index += 1;
                midpoint(point.point, next.point)
            };
            for step in 1..=8 {
                let t = step as f32 / 8.0;
                polygon.push(quadratic(current, point.point, end, t));
            }
            current = end;
        }
    }
    if polygon.last().copied() != Some(start) {
        polygon.push(start);
    }
    polygon
}

fn composite_contours(
    font: &TrueTypeProgram,
    data: &[u8],
    depth: usize,
) -> Result<Vec<Vec<FontPoint>>, DocsightError> {
    let mut cursor = 10usize;
    let mut contours = Vec::new();
    let mut more = true;
    while more {
        let flags = u16_at(data, cursor)?;
        cursor += 2;
        let glyph = u16_at(data, cursor)?;
        cursor += 2;
        let (arg_x, arg_y) = if flags & 1 != 0 {
            let x = i16_at(data, cursor)?;
            let y = i16_at(data, cursor + 2)?;
            cursor += 4;
            (x, y)
        } else {
            let x = i8::from_ne_bytes([*data
                .get(cursor)
                .ok_or_else(|| malformed("TrueType composite arguments are truncated"))?])
                as i16;
            let y = i8::from_ne_bytes([*data
                .get(cursor + 1)
                .ok_or_else(|| malformed("TrueType composite arguments are truncated"))?])
                as i16;
            cursor += 2;
            (x, y)
        };
        if flags & 2 == 0 {
            return Err(DocsightError::UnsupportedFeature {
                feature: "TrueType composite point attachment".to_owned(),
            });
        }
        let (a, b, c, d) = if flags & 0x80 != 0 {
            let a = i16_at(data, cursor)? as f32 / 16384.0;
            let b = i16_at(data, cursor + 2)? as f32 / 16384.0;
            let c = i16_at(data, cursor + 4)? as f32 / 16384.0;
            let d = i16_at(data, cursor + 6)? as f32 / 16384.0;
            cursor += 8;
            (a, b, c, d)
        } else if flags & 0x40 != 0 {
            let a = i16_at(data, cursor)? as f32 / 16384.0;
            let d = i16_at(data, cursor + 2)? as f32 / 16384.0;
            cursor += 4;
            (a, 0.0, 0.0, d)
        } else if flags & 0x08 != 0 {
            let a = i16_at(data, cursor)? as f32 / 16384.0;
            cursor += 2;
            (a, 0.0, 0.0, a)
        } else {
            (1.0, 0.0, 0.0, 1.0)
        };
        let child_index = usize::from(glyph);
        let child_start = *font
            .loca
            .get(child_index)
            .ok_or_else(|| malformed("TrueType composite glyph id exceeds loca table"))?
            as usize;
        let child_end = *font
            .loca
            .get(child_index + 1)
            .ok_or_else(|| malformed("TrueType composite glyph id exceeds loca table"))?
            as usize;
        let child = font
            .data
            .get(font.glyf_offset + child_start..font.glyf_offset + child_end)
            .ok_or_else(|| malformed("TrueType composite glyph is outside glyf table"))?;
        for polygon in font.contours(child, depth)? {
            contours.push(
                polygon
                    .into_iter()
                    .map(|point| FontPoint {
                        x: a * point.x + c * point.y + f32::from(arg_x),
                        y: b * point.x + d * point.y + f32::from(arg_y),
                    })
                    .collect(),
            );
        }
        more = flags & 0x20 != 0;
        if !more && flags & 0x100 != 0 {
            let length = usize::from(u16_at(data, cursor)?);
            cursor += 2 + length;
        }
    }
    if cursor > data.len() {
        return Err(malformed("TrueType composite glyph is truncated"));
    }
    Ok(contours)
}

fn midpoint(first: FontPoint, second: FontPoint) -> FontPoint {
    FontPoint {
        x: (first.x + second.x) * 0.5,
        y: (first.y + second.y) * 0.5,
    }
}
fn quadratic(start: FontPoint, control: FontPoint, end: FontPoint, t: f32) -> FontPoint {
    let inverse = 1.0 - t;
    FontPoint {
        x: inverse * inverse * start.x + 2.0 * inverse * t * control.x + t * t * end.x,
        y: inverse * inverse * start.y + 2.0 * inverse * t * control.y + t * t * end.y,
    }
}

fn u16_at(data: &[u8], offset: usize) -> Result<u16, DocsightError> {
    let bytes = data
        .get(
            offset
                ..offset
                    .checked_add(2)
                    .ok_or_else(|| malformed("TrueType offset overflow"))?,
        )
        .ok_or_else(|| malformed("TrueType table is truncated"))?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}
fn i16_at(data: &[u8], offset: usize) -> Result<i16, DocsightError> {
    Ok(i16::from_be_bytes(u16_at(data, offset)?.to_be_bytes()))
}
fn u32_at(data: &[u8], offset: usize) -> Result<u32, DocsightError> {
    let bytes = data
        .get(
            offset
                ..offset
                    .checked_add(4)
                    .ok_or_else(|| malformed("TrueType offset overflow"))?,
        )
        .ok_or_else(|| malformed("TrueType table is truncated"))?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}
fn malformed(message: impl Into<String>) -> DocsightError {
    DocsightError::MalformedDocument {
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::TrueTypeProgram;
    use docsight_core::DocsightError;

    #[test]
    fn rejects_non_truetype_programs() {
        assert!(matches!(
            TrueTypeProgram::parse(Vec::new()),
            Err(DocsightError::UnsupportedFeature { feature }) if feature.contains("TrueType")
        ));
    }

    #[test]
    fn rejects_truncated_table_directory() {
        let mut bytes = b"\x00\x01\x00\x00".to_vec();
        bytes.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
        assert!(matches!(
            TrueTypeProgram::parse(bytes),
            Err(DocsightError::MalformedDocument { .. })
        ));
    }

    #[test]
    fn cmap_ranges_match_format_0_4_6_12_and_overlap_lookups() -> Result<(), DocsightError> {
        use super::{CmapRange, CmapTable, parse_cmap0, parse_cmap4, parse_cmap6, parse_cmap12};

        let mut f0 = vec![0_u8; 262];
        f0[6 + 0x41] = 3;
        f0[6 + 0x42] = 4;
        f0[6 + 0x43] = 5;
        f0[6 + 0x50] = 10;
        let t0 = parse_cmap0(&f0, 0)?;
        assert_eq!(t0.ranges.len(), 2);
        assert_eq!(t0.get(0x41), Some(3));
        assert_eq!(t0.get(0x42), Some(4));
        assert_eq!(t0.get(0x43), Some(5));
        assert_eq!(t0.get(0x44), None);
        assert_eq!(t0.get(0x50), Some(10));

        let mut f4 = vec![0_u8; 16 + 2 * 8];
        let f4_len = f4.len() as u16;
        f4[2..4].copy_from_slice(&f4_len.to_be_bytes());
        f4[6..8].copy_from_slice(&4_u16.to_be_bytes());
        f4[14..16].copy_from_slice(&0x0043_u16.to_be_bytes());
        f4[16..18].copy_from_slice(&0xffff_u16.to_be_bytes());
        f4[20..22].copy_from_slice(&0x0041_u16.to_be_bytes());
        f4[22..24].copy_from_slice(&0xffff_u16.to_be_bytes());
        f4[24..26].copy_from_slice(&(-0x0040_i16).to_be_bytes());
        f4[26..28].copy_from_slice(&1_i16.to_be_bytes());
        let t4 = parse_cmap4(&f4, 0)?;
        assert_eq!(t4.get(0x40), None);
        assert_eq!(t4.get(0x41), Some(1));
        assert_eq!(t4.get(0x43), Some(3));
        assert_eq!(t4.get(0xffff), None);

        let mut f6 = vec![0_u8; 10 + 6];
        f6[6..8].copy_from_slice(&0x20_u16.to_be_bytes());
        f6[8..10].copy_from_slice(&3_u16.to_be_bytes());
        f6[10..12].copy_from_slice(&7_u16.to_be_bytes());
        f6[12..14].copy_from_slice(&0_u16.to_be_bytes());
        f6[14..16].copy_from_slice(&9_u16.to_be_bytes());
        let t6 = parse_cmap6(&f6, 0)?;
        assert_eq!(t6.get(0x20), Some(7));
        assert_eq!(t6.get(0x21), None);
        assert_eq!(t6.get(0x22), Some(9));

        let mut f12 = vec![0_u8; 16 + 12];
        let f12_len = f12.len() as u32;
        f12[4..8].copy_from_slice(&f12_len.to_be_bytes());
        f12[12..16].copy_from_slice(&1_u32.to_be_bytes());
        f12[16..20].copy_from_slice(&0x1_0000_u32.to_be_bytes());
        f12[20..24].copy_from_slice(&0x1_0fff_u32.to_be_bytes());
        f12[24..28].copy_from_slice(&100_u32.to_be_bytes());
        let t12 = parse_cmap12(&f12, 0)?;
        assert_eq!(t12.ranges.len(), 1);
        assert_eq!(t12.get(0x0_ffff), None);
        assert_eq!(t12.get(0x1_0000), Some(100));
        assert_eq!(t12.get(0x1_0fff), Some(100 + 0x0fff));
        assert_eq!(t12.get(0x1_1000), None);

        let overlapped = CmapTable::from_normalized_ranges(vec![
            CmapRange {
                start_code: 10,
                end_code: 20,
                start_glyph: 1,
            },
            CmapRange {
                start_code: 15,
                end_code: 16,
                start_glyph: 50,
            },
        ]);
        assert_eq!(overlapped.get(14), Some(5));
        assert_eq!(overlapped.get(15), Some(50));
        assert_eq!(overlapped.get(16), Some(51));
        assert_eq!(overlapped.get(17), Some(8));
        Ok(())
    }
}
