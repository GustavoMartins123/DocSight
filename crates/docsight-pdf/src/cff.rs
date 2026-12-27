use hayro_font::{Matrix, OutlineBuilder};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

const MAX_OPERANDS_LEN: usize = 48;
const MAX_ARGUMENTS_STACK_LEN: usize = 48;
const STACK_LIMIT: u8 = 10;
const FLOAT_STACK_LEN: usize = 64;
const END_OF_FLOAT_FLAG: u8 = 0x0f;
const TWO_BYTE_OPERATOR_MARK: u8 = 12;

#[derive(Clone, Debug)]
pub(crate) enum CffOutlineError {
    NoGlyph,
    InvalidOperator,
    UnsupportedOperator,
    InvalidArgumentsStackLength,
    MissingMoveTo,
    MissingEndChar,
    DataAfterEndChar,
    ReadOutOfBounds,
    NestingLimitReached,
    InvalidSubroutineIndex,
    NoLocalSubroutines,
    InvalidSeacCode,
}

impl CffOutlineError {
    pub(crate) fn message(&self) -> &'static str {
        match self {
            Self::NoGlyph => "glyph index is missing",
            Self::InvalidOperator => "invalid charstring operator",
            Self::UnsupportedOperator => "unsupported charstring operator",
            Self::InvalidArgumentsStackLength => "invalid charstring operand count",
            Self::MissingMoveTo => "drawing operator precedes moveto",
            Self::MissingEndChar => "charstring is missing endchar",
            Self::DataAfterEndChar => "trailing data after endchar",
            Self::ReadOutOfBounds => "truncated charstring",
            Self::NestingLimitReached => "subroutine nesting limit exceeded",
            Self::InvalidSubroutineIndex => "invalid subroutine index",
            Self::NoLocalSubroutines => "local subroutines are absent",
            Self::InvalidSeacCode => "invalid seac component code",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum OffsetSize {
    Size1 = 1,
    Size2 = 2,
    Size3 = 3,
    Size4 = 4,
}

impl OffsetSize {
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Size1),
            2 => Some(Self::Size2),
            3 => Some(Self::Size3),
            4 => Some(Self::Size4),
            _ => None,
        }
    }

    fn width(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct IndexSpan {
    data_start: usize,
    offsets_start: usize,
    count: u32,
    offset_size: Option<OffsetSize>,
}

impl IndexSpan {
    fn len(self) -> u32 {
        self.count
    }

    fn offset_at(self, data: &[u8], index: u32) -> Option<usize> {
        let size = self.offset_size?;
        if index > self.count {
            return None;
        }
        let start = self
            .offsets_start
            .checked_add(usize::try_from(index).ok()?.checked_mul(size.width())?)?;
        let raw = match size {
            OffsetSize::Size1 => u32::from(*data.get(start)?),
            OffsetSize::Size2 => u32::from(u16::from_be_bytes([
                *data.get(start)?,
                *data.get(start.checked_add(1)?)?,
            ])),
            OffsetSize::Size3 => {
                (u32::from(*data.get(start)?) << 16)
                    | (u32::from(*data.get(start.checked_add(1)?)?) << 8)
                    | u32::from(*data.get(start.checked_add(2)?)?)
            }
            OffsetSize::Size4 => u32::from_be_bytes([
                *data.get(start)?,
                *data.get(start.checked_add(1)?)?,
                *data.get(start.checked_add(2)?)?,
                *data.get(start.checked_add(3)?)?,
            ]),
        };
        usize::try_from(raw.checked_sub(1)?).ok()
    }

    fn get(self, data: &[u8], index: u32) -> Option<&[u8]> {
        let next = index.checked_add(1)?;
        let start = self.data_start.checked_add(self.offset_at(data, index)?)?;
        let end = self.data_start.checked_add(self.offset_at(data, next)?)?;
        data.get(start..end)
    }
}

#[derive(Clone, Debug)]
enum Charset {
    IsoAdobe,
    Expert,
    ExpertSubset,
    Format0(Vec<u16>),
    Format1(Vec<(u16, u8)>),
    Format2(Vec<(u16, u16)>),
}

impl Charset {
    fn sid_to_gid(&self, sid: u16) -> Option<u16> {
        if sid == 0 {
            return Some(0);
        }
        match self {
            Self::IsoAdobe => (sid <= 228).then_some(sid),
            Self::Expert | Self::ExpertSubset => None,
            Self::Format0(entries) => entries
                .iter()
                .position(|&candidate| candidate == sid)
                .and_then(|index| u16::try_from(index).ok()?.checked_add(1)),
            Self::Format1(ranges) => {
                let mut gid = 1_u32;
                for &(first, left) in ranges {
                    let last = u32::from(first).checked_add(u32::from(left))?;
                    if u32::from(sid) >= u32::from(first) && u32::from(sid) <= last {
                        return u16::try_from(gid.checked_add(u32::from(sid - first))?).ok();
                    }
                    gid = gid.checked_add(u32::from(left) + 1)?;
                }
                None
            }
            Self::Format2(ranges) => {
                let mut gid = 1_u32;
                for &(first, left) in ranges {
                    let last = u32::from(first).checked_add(u32::from(left))?;
                    if u32::from(sid) >= u32::from(first) && u32::from(sid) <= last {
                        return u16::try_from(gid.checked_add(u32::from(sid - first))?).ok();
                    }
                    gid = gid.checked_add(u32::from(left) + 1)?;
                }
                None
            }
        }
    }

    fn gid_to_sid(&self, gid: u16) -> Option<u16> {
        match self {
            Self::IsoAdobe => (gid <= 228).then_some(gid),
            Self::Expert => EXPERT_ENCODING.get(usize::from(gid)).copied(),
            Self::ExpertSubset => EXPERT_SUBSET_ENCODING.get(usize::from(gid)).copied(),
            Self::Format0(entries) => {
                if gid == 0 {
                    Some(0)
                } else {
                    entries.get(usize::from(gid - 1)).copied()
                }
            }
            Self::Format1(ranges) => {
                if gid == 0 {
                    return Some(0);
                }
                let mut remaining = gid - 1;
                for &(first, left) in ranges {
                    if remaining <= u16::from(left) {
                        return remaining.checked_add(first);
                    }
                    remaining = remaining.checked_sub(u16::from(left) + 1)?;
                }
                None
            }
            Self::Format2(ranges) => {
                if gid == 0 {
                    return Some(0);
                }
                let mut remaining = gid - 1;
                for &(first, left) in ranges {
                    if remaining <= left {
                        return remaining.checked_add(first);
                    }
                    remaining = remaining.checked_sub(left.checked_add(1)?)?;
                }
                None
            }
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::IsoAdobe | Self::Expert | Self::ExpertSubset => 0,
            Self::Format0(entries) => entries
                .capacity()
                .saturating_mul(std::mem::size_of::<u16>()),
            Self::Format1(ranges) => ranges
                .capacity()
                .saturating_mul(std::mem::size_of::<(u16, u8)>()),
            Self::Format2(ranges) => ranges
                .capacity()
                .saturating_mul(std::mem::size_of::<(u16, u16)>()),
        }
    }
}

#[derive(Clone, Debug)]
enum EncodingKind {
    Standard,
    Expert,
    Format0(Vec<u8>),
    Format1(Vec<(u8, u8)>),
}

#[derive(Clone, Debug)]
struct Encoding {
    kind: EncodingKind,
    supplemental: Vec<(u8, u16)>,
}

impl Encoding {
    fn standard() -> Self {
        Self {
            kind: EncodingKind::Standard,
            supplemental: Vec::new(),
        }
    }

    fn expert() -> Self {
        Self {
            kind: EncodingKind::Expert,
            supplemental: Vec::new(),
        }
    }

    fn code_to_gid(&self, charset: &Charset, code: u8) -> Option<u16> {
        if let Some(&(_, sid)) = self.supplemental.iter().find(|&&(entry, _)| entry == code) {
            return charset.sid_to_gid(sid);
        }
        match &self.kind {
            EncodingKind::Standard | EncodingKind::Expert => {
                charset.sid_to_gid(u16::from(STANDARD_ENCODING[usize::from(code)]))
            }
            EncodingKind::Format0(codes) => codes
                .iter()
                .position(|&candidate| candidate == code)
                .and_then(|index| u16::try_from(index).ok()?.checked_add(1)),
            EncodingKind::Format1(ranges) => {
                let mut gid = 1_u32;
                for &(first, left) in ranges {
                    let end = first.saturating_add(left);
                    if (first..=end).contains(&code) {
                        return u16::try_from(gid.checked_add(u32::from(code - first))?).ok();
                    }
                    gid = gid.checked_add(u32::from(left) + 1)?;
                }
                None
            }
        }
    }

    fn heap_bytes(&self) -> usize {
        let kind_bytes = match &self.kind {
            EncodingKind::Standard | EncodingKind::Expert => 0,
            EncodingKind::Format0(codes) => codes.capacity(),
            EncodingKind::Format1(ranges) => ranges
                .capacity()
                .saturating_mul(std::mem::size_of::<(u8, u8)>()),
        };
        kind_bytes.saturating_add(
            self.supplemental
                .capacity()
                .saturating_mul(std::mem::size_of::<(u8, u16)>()),
        )
    }
}

#[derive(Clone, Debug)]
enum FdSelect {
    Format0(Vec<u8>),
    Format3(Vec<(u16, u8)>, u16),
}

impl FdSelect {
    fn font_dict_index(&self, glyph_id: u16) -> Option<u8> {
        match self {
            Self::Format0(entries) => entries.get(usize::from(glyph_id)).copied(),
            Self::Format3(ranges, sentinel) => {
                for index in 0..ranges.len() {
                    let (first, fd) = ranges[index];
                    let next_first = ranges.get(index + 1).map_or(*sentinel, |&(next, _)| next);
                    if (first..next_first).contains(&glyph_id) {
                        return Some(fd);
                    }
                }
                None
            }
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::Format0(entries) => entries.capacity(),
            Self::Format3(ranges, _) => ranges
                .capacity()
                .saturating_mul(std::mem::size_of::<(u16, u8)>()),
        }
    }
}

#[derive(Clone, Debug)]
struct SidMetadata {
    local_subrs: IndexSpan,
    default_width: f32,
    nominal_width: f32,
    encoding: Encoding,
}

#[derive(Clone, Copy, Debug)]
struct CidPrivateMetrics {
    local_subrs: Option<IndexSpan>,
    default_width: f32,
    nominal_width: f32,
}

#[derive(Clone, Debug)]
struct CidMetadata {
    fd_array: IndexSpan,
    fd_select: FdSelect,
    private_cache: RefCell<BTreeMap<u8, CidPrivateMetrics>>,
}

#[derive(Clone, Debug)]
enum FontKind {
    Sid(SidMetadata),
    Cid(CidMetadata),
}

#[derive(Clone, Debug)]
pub(crate) struct CffTable {
    data: Arc<[u8]>,
    strings: IndexSpan,
    global_subrs: IndexSpan,
    charset: Charset,
    matrix: Matrix,
    char_strings: IndexSpan,
    kind: FontKind,
}

impl CffTable {
    pub(crate) fn parse(data: Arc<[u8]>) -> Option<Self> {
        let bytes = data.as_ref();
        let mut cursor = Reader::new(bytes);
        let major = cursor.read_u8()?;
        let _minor = cursor.read_u8()?;
        let header_size = cursor.read_u8()?;
        let _off_size = cursor.read_u8()?;
        if major != 1 {
            return None;
        }
        if header_size > 4 {
            cursor.advance(usize::from(header_size) - 4)?;
        }
        let _names = parse_index(&mut cursor)?;
        let top_dict_index = parse_index(&mut cursor)?;
        let top_dict_data = top_dict_index.get(bytes, 0)?;
        let top_dict = parse_top_dict(top_dict_data)?;
        if top_dict.char_strings_offset == 0 {
            return None;
        }
        let strings = parse_index(&mut cursor)?;
        let global_subrs = parse_index(&mut cursor)?;
        let char_strings = parse_index(&mut Reader::new_at(bytes, top_dict.char_strings_offset)?)?;
        let number_of_glyphs = u16::try_from(char_strings.len()).ok()?;
        if number_of_glyphs == 0 {
            return None;
        }
        let charset = match top_dict.charset_offset {
            Some(0) | None => Charset::IsoAdobe,
            Some(1) => Charset::Expert,
            Some(2) => Charset::ExpertSubset,
            Some(offset) => parse_charset(number_of_glyphs, &mut Reader::new_at(bytes, offset)?)?,
        };
        let kind = if top_dict.has_ros {
            let charset_offset = top_dict.charset_offset?;
            if charset_offset <= 2 {
                return None;
            }
            let fd_array = parse_index(&mut Reader::new_at(bytes, top_dict.fd_array_offset?)?)?;
            let fd_select = parse_fd_select(
                number_of_glyphs,
                &mut Reader::new_at(bytes, top_dict.fd_select_offset?)?,
            )?;
            FontKind::Cid(CidMetadata {
                fd_array,
                fd_select,
                private_cache: RefCell::new(BTreeMap::new()),
            })
        } else {
            let encoding = match top_dict.encoding_offset {
                Some(0) | None => Encoding::standard(),
                Some(1) => Encoding::expert(),
                Some(offset) => parse_encoding(&mut Reader::new_at(bytes, offset)?)?,
            };
            let mut local_subrs = IndexSpan::default();
            let mut default_width = 0.0;
            let mut nominal_width = 0.0;
            if let Some(range) = top_dict.private_dict_range {
                let private_data = bytes.get(range.clone())?;
                let private_dict = parse_private_dict(private_data);
                default_width = private_dict.default_width.unwrap_or(0.0);
                nominal_width = private_dict.nominal_width.unwrap_or(0.0);
                if let Some(subrs_offset) = private_dict.local_subroutines_offset {
                    let start = range.start.checked_add(subrs_offset)?;
                    local_subrs = parse_index(&mut Reader::new_at(bytes, start)?)?;
                }
            }
            FontKind::Sid(SidMetadata {
                local_subrs,
                default_width,
                nominal_width,
                encoding,
            })
        };
        Some(Self {
            data,
            strings,
            global_subrs,
            charset,
            matrix: top_dict.matrix,
            char_strings,
            kind,
        })
    }

    pub(crate) fn matrix(&self) -> Matrix {
        self.matrix
    }

    pub(crate) fn is_cid(&self) -> bool {
        matches!(self.kind, FontKind::Cid(_))
    }

    pub(crate) fn metadata_cache_size(&self) -> usize {
        let kind_bytes = match &self.kind {
            FontKind::Sid(sid) => sid.encoding.heap_bytes(),
            FontKind::Cid(cid) => cid.fd_select.heap_bytes().saturating_add(
                cid.private_cache
                    .borrow()
                    .len()
                    .saturating_mul(std::mem::size_of::<(u8, CidPrivateMetrics)>()),
            ),
        };
        self.charset.heap_bytes().saturating_add(kind_bytes)
    }

    pub(crate) fn glyph_index(&self, code_point: u8) -> Option<u16> {
        match &self.kind {
            FontKind::Sid(sid) => sid
                .encoding
                .code_to_gid(&self.charset, code_point)
                .or_else(|| Encoding::standard().code_to_gid(&self.charset, code_point)),
            FontKind::Cid(_) => None,
        }
    }

    pub(crate) fn glyph_index_by_cid(&self, cid: u16) -> Option<u16> {
        match &self.kind {
            FontKind::Sid(_) => None,
            FontKind::Cid(_) => self.charset.sid_to_gid(cid),
        }
    }

    pub(crate) fn glyph_index_by_name(&self, name: &str) -> Option<u16> {
        match &self.kind {
            FontKind::Sid(_) => {
                let sid = if let Some(index) = STANDARD_NAMES.iter().position(|&item| item == name)
                {
                    u16::try_from(index).ok()?
                } else {
                    let mut found = None;
                    for index in 0..self.strings.len() {
                        if self.strings.get(&self.data, index)? == name.as_bytes() {
                            found =
                                Some(u16::try_from(STANDARD_NAMES.len() + index as usize).ok()?);
                            break;
                        }
                    }
                    found?
                };
                self.charset.sid_to_gid(sid)
            }
            FontKind::Cid(_) => None,
        }
    }

    pub(crate) fn glyph_name(&self, glyph_id: u16) -> Option<&str> {
        match &self.kind {
            FontKind::Sid(_) => {
                let sid = usize::from(self.charset.gid_to_sid(glyph_id)?);
                match STANDARD_NAMES.get(sid) {
                    Some(&name) => Some(name),
                    None => {
                        let index = u32::try_from(sid.checked_sub(STANDARD_NAMES.len())?).ok()?;
                        std::str::from_utf8(self.strings.get(&self.data, index)?).ok()
                    }
                }
            }
            FontKind::Cid(_) => None,
        }
    }

    pub(crate) fn outline_and_width(
        &self,
        glyph_id: u16,
        builder: &mut dyn OutlineBuilder,
    ) -> Result<Option<u16>, CffOutlineError> {
        let char_string = self
            .char_strings
            .get(&self.data, u32::from(glyph_id))
            .ok_or(CffOutlineError::NoGlyph)?;
        let local_subrs = match &self.kind {
            FontKind::Sid(sid) => Some(sid.local_subrs),
            FontKind::Cid(_) => None,
        };
        let mut ctx = CharStringContext {
            table: self,
            width: None,
            stems_len: 0,
            has_endchar: false,
            has_seac: false,
            glyph_id,
            local_subrs,
        };
        let mut parser = CharStringParser {
            stack: ArgStack::new(),
            builder,
            x: 0.0,
            y: 0.0,
            has_move_to: false,
            is_first_move_to: true,
        };
        eval_char_string(&mut ctx, char_string, 0, &mut parser)?;
        if !ctx.has_endchar {
            return Err(CffOutlineError::MissingEndChar);
        }
        let (default_width, nominal_width) = match &self.kind {
            FontKind::Sid(sid) => (sid.default_width, sid.nominal_width),
            FontKind::Cid(cid) => {
                let metrics = self.cid_private_metrics(cid, glyph_id);
                (metrics.default_width, metrics.nominal_width)
            }
        };
        let width = ctx
            .width
            .map_or(default_width, |delta| nominal_width + delta);
        if !width.is_finite() || width < 0.0 || width > f32::from(u16::MAX) {
            return Ok(None);
        }
        Ok(u16::try_from(width as i32).ok())
    }

    fn cid_private_metrics(&self, cid: &CidMetadata, glyph_id: u16) -> CidPrivateMetrics {
        let Some(fd_index) = cid.fd_select.font_dict_index(glyph_id) else {
            return CidPrivateMetrics {
                local_subrs: None,
                default_width: 0.0,
                nominal_width: 0.0,
            };
        };
        if let Some(&cached) = cid.private_cache.borrow().get(&fd_index) {
            return cached;
        }
        let parsed = (|| -> Option<CidPrivateMetrics> {
            let font_dict_data = cid.fd_array.get(&self.data, u32::from(fd_index))?;
            let private_range = parse_font_dict(font_dict_data)?;
            let private_data = self.data.get(private_range.clone())?;
            let private_dict = parse_private_dict(private_data);
            let local_subrs = private_dict.local_subroutines_offset.and_then(|offset| {
                let start = private_range.start.checked_add(offset)?;
                parse_index(&mut Reader::new_at(&self.data, start)?)
            });
            Some(CidPrivateMetrics {
                local_subrs,
                default_width: private_dict.default_width.unwrap_or(0.0),
                nominal_width: private_dict.nominal_width.unwrap_or(0.0),
            })
        })()
        .unwrap_or(CidPrivateMetrics {
            local_subrs: None,
            default_width: 0.0,
            nominal_width: 0.0,
        });
        cid.private_cache.borrow_mut().insert(fd_index, parsed);
        parsed
    }

    fn cid_local_subrs(&self, cid: &CidMetadata, glyph_id: u16) -> Option<IndexSpan> {
        self.cid_private_metrics(cid, glyph_id).local_subrs
    }
}

#[derive(Clone, Copy)]
struct Reader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    fn new_at(data: &'a [u8], offset: usize) -> Option<Self> {
        (offset <= data.len()).then_some(Self { data, offset })
    }

    fn at_end(self) -> bool {
        self.offset >= self.data.len()
    }

    fn advance(&mut self, count: usize) -> Option<()> {
        let next = self.offset.checked_add(count)?;
        if next > self.data.len() {
            return None;
        }
        self.offset = next;
        Some(())
    }

    fn read_bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let start = self.offset;
        let end = start.checked_add(count)?;
        let slice = self.data.get(start..end)?;
        self.offset = end;
        Some(slice)
    }

    fn read_u8(&mut self) -> Option<u8> {
        let byte = *self.data.get(self.offset)?;
        self.offset += 1;
        Some(byte)
    }

    fn read_u16(&mut self) -> Option<u16> {
        let bytes = self.read_bytes(2)?;
        Some(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn read_i16(&mut self) -> Option<i16> {
        self.read_u16().map(|value| value as i16)
    }

    fn read_u32(&mut self) -> Option<u32> {
        let bytes = self.read_bytes(4)?;
        Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_i32(&mut self) -> Option<i32> {
        self.read_u32().map(|value| value as i32)
    }
}

fn parse_index(reader: &mut Reader<'_>) -> Option<IndexSpan> {
    let count = u32::from(reader.read_u16()?);
    if count == 0 {
        return Some(IndexSpan::default());
    }
    let offset_size = OffsetSize::from_byte(reader.read_u8()?)?;
    let offsets_start = reader.offset;
    let offsets_len = usize::try_from(count.checked_add(1)?)
        .ok()?
        .checked_mul(offset_size.width())?;
    reader.advance(offsets_len)?;
    let data_start = reader.offset;
    let span = IndexSpan {
        data_start,
        offsets_start,
        count,
        offset_size: Some(offset_size),
    };
    let last_offset = span.offset_at(reader.data, count)?;
    reader.advance(last_offset)?;
    Some(span)
}

fn parse_charset(number_of_glyphs: u16, reader: &mut Reader<'_>) -> Option<Charset> {
    let format = reader.read_u8()?;
    let mut remaining = number_of_glyphs.checked_sub(1)?;
    match format {
        0 => {
            let mut entries = Vec::with_capacity(usize::from(remaining));
            for _ in 0..remaining {
                entries.push(reader.read_u16()?);
            }
            Some(Charset::Format0(entries))
        }
        1 => {
            let mut ranges = Vec::new();
            while remaining > 0 {
                let first = reader.read_u16()?;
                let left = reader.read_u8()?;
                remaining = remaining.checked_sub(u16::from(left) + 1)?;
                ranges.push((first, left));
            }
            Some(Charset::Format1(ranges))
        }
        2 => {
            let mut ranges = Vec::new();
            while remaining > 0 {
                let first = reader.read_u16()?;
                let left = reader.read_u16()?;
                remaining = remaining.checked_sub(left.checked_add(1)?)?;
                ranges.push((first, left));
            }
            Some(Charset::Format2(ranges))
        }
        _ => None,
    }
}

fn parse_encoding(reader: &mut Reader<'_>) -> Option<Encoding> {
    let format = reader.read_u8()?;
    let has_supplemental = format & 0x80 != 0;
    let count = usize::from(reader.read_u8()?);
    let kind = match format & 0x7f {
        0 => {
            let mut codes = Vec::with_capacity(count);
            for _ in 0..count {
                codes.push(reader.read_u8()?);
            }
            EncodingKind::Format0(codes)
        }
        1 => {
            let mut ranges = Vec::with_capacity(count);
            for _ in 0..count {
                ranges.push((reader.read_u8()?, reader.read_u8()?));
            }
            EncodingKind::Format1(ranges)
        }
        _ => return None,
    };
    let supplemental = if has_supplemental {
        let sup_count = usize::from(reader.read_u8()?);
        let mut items = Vec::with_capacity(sup_count);
        for _ in 0..sup_count {
            items.push((reader.read_u8()?, reader.read_u16()?));
        }
        items
    } else {
        Vec::new()
    };
    Some(Encoding { kind, supplemental })
}

fn parse_fd_select(number_of_glyphs: u16, reader: &mut Reader<'_>) -> Option<FdSelect> {
    match reader.read_u8()? {
        0 => {
            let mut entries = Vec::with_capacity(usize::from(number_of_glyphs));
            for _ in 0..number_of_glyphs {
                entries.push(reader.read_u8()?);
            }
            Some(FdSelect::Format0(entries))
        }
        3 => {
            let count = usize::from(reader.read_u16()?);
            if count == 0 {
                return None;
            }
            let mut ranges = Vec::with_capacity(count);
            for _ in 0..count {
                ranges.push((reader.read_u16()?, reader.read_u8()?));
            }
            let sentinel = reader.read_u16()?;
            Some(FdSelect::Format3(ranges, sentinel))
        }
        _ => None,
    }
}

#[derive(Default)]
struct TopDict {
    charset_offset: Option<usize>,
    encoding_offset: Option<usize>,
    char_strings_offset: usize,
    private_dict_range: Option<Range<usize>>,
    matrix: Matrix,
    has_ros: bool,
    fd_array_offset: Option<usize>,
    fd_select_offset: Option<usize>,
}

#[derive(Default)]
struct PrivateDict {
    local_subroutines_offset: Option<usize>,
    default_width: Option<f32>,
    nominal_width: Option<f32>,
}

fn parse_top_dict(data: &[u8]) -> Option<TopDict> {
    let mut dict = TopDict::default();
    let mut parser = DictParser::new(data);
    while let Some(operator) = parser.next_operator() {
        match operator {
            15 => dict.charset_offset = parser.parse_offset(),
            16 => dict.encoding_offset = parser.parse_offset(),
            17 => dict.char_strings_offset = parser.parse_offset()?,
            18 => dict.private_dict_range = parser.parse_range(),
            1207 => {
                parser.parse_operands()?;
                let operands = parser.operands();
                if operands.len() == 6 {
                    dict.matrix = Matrix {
                        sx: operands[0] as f32,
                        ky: operands[1] as f32,
                        kx: operands[2] as f32,
                        sy: operands[3] as f32,
                        tx: operands[4] as f32,
                        ty: operands[5] as f32,
                    };
                }
            }
            1230 => dict.has_ros = true,
            1236 => dict.fd_array_offset = parser.parse_offset(),
            1237 => dict.fd_select_offset = parser.parse_offset(),
            _ => {}
        }
    }
    Some(dict)
}

fn parse_private_dict(data: &[u8]) -> PrivateDict {
    let mut dict = PrivateDict::default();
    let mut parser = DictParser::new(data);
    while let Some(operator) = parser.next_operator() {
        match operator {
            19 => dict.local_subroutines_offset = parser.parse_offset(),
            20 => dict.default_width = parser.parse_number().map(|value| value as f32),
            21 => dict.nominal_width = parser.parse_number().map(|value| value as f32),
            _ => {}
        }
    }
    dict
}

fn parse_font_dict(data: &[u8]) -> Option<Range<usize>> {
    let mut parser = DictParser::new(data);
    while let Some(operator) = parser.next_operator() {
        if operator == 18 {
            return parser.parse_range();
        }
    }
    None
}

struct DictParser<'a> {
    data: &'a [u8],
    offset: usize,
    operands_offset: usize,
    operands: [f64; MAX_OPERANDS_LEN],
    operands_len: usize,
}

impl<'a> DictParser<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            offset: 0,
            operands_offset: 0,
            operands: [0.0; MAX_OPERANDS_LEN],
            operands_len: 0,
        }
    }

    fn next_operator(&mut self) -> Option<u16> {
        let mut reader = Reader::new_at(self.data, self.offset)?;
        self.operands_offset = self.offset;
        while !reader.at_end() {
            let byte = reader.read_u8()?;
            if is_dict_one_byte_op(byte) {
                let operator = if byte == TWO_BYTE_OPERATOR_MARK {
                    1200_u16.checked_add(u16::from(reader.read_u8()?))?
                } else {
                    u16::from(byte)
                };
                self.offset = reader.offset;
                return Some(operator);
            }
            skip_dict_number(byte, &mut reader)?;
        }
        None
    }

    fn parse_operands(&mut self) -> Option<()> {
        let mut reader = Reader::new_at(self.data, self.operands_offset)?;
        self.operands_len = 0;
        while !reader.at_end() {
            let byte = reader.read_u8()?;
            if is_dict_one_byte_op(byte) {
                break;
            }
            let value = parse_dict_number(byte, &mut reader)?;
            if self.operands_len >= MAX_OPERANDS_LEN {
                break;
            }
            self.operands[self.operands_len] = value;
            self.operands_len += 1;
        }
        Some(())
    }

    fn operands(&self) -> &[f64] {
        &self.operands[..self.operands_len]
    }

    fn parse_number(&mut self) -> Option<f64> {
        self.parse_operands()?;
        self.operands().first().copied()
    }

    fn parse_offset(&mut self) -> Option<usize> {
        self.parse_operands()?;
        let operands = self.operands();
        if operands.len() == 1 {
            non_negative_usize(operands[0])
        } else {
            None
        }
    }

    fn parse_range(&mut self) -> Option<Range<usize>> {
        self.parse_operands()?;
        let operands = self.operands();
        if operands.len() == 2 {
            let len = non_negative_usize(operands[0])?;
            let start = non_negative_usize(operands[1])?;
            let end = start.checked_add(len)?;
            Some(start..end)
        } else {
            None
        }
    }
}

fn non_negative_usize(value: f64) -> Option<usize> {
    if !value.is_finite() || value < 0.0 || value > f64::from(i32::MAX) {
        return None;
    }
    usize::try_from(value as i32).ok()
}

fn is_dict_one_byte_op(byte: u8) -> bool {
    matches!(byte, 0..=27 | 31 | 255)
}

fn parse_dict_number(b0: u8, reader: &mut Reader<'_>) -> Option<f64> {
    match b0 {
        28 => Some(f64::from(reader.read_i16()?)),
        29 => Some(f64::from(reader.read_i32()?)),
        30 => parse_dict_float(reader),
        32..=246 => Some(f64::from(i32::from(b0) - 139)),
        247..=250 => {
            let b1 = i32::from(reader.read_u8()?);
            Some(f64::from((i32::from(b0) - 247) * 256 + b1 + 108))
        }
        251..=254 => {
            let b1 = i32::from(reader.read_u8()?);
            Some(f64::from(-(i32::from(b0) - 251) * 256 - b1 - 108))
        }
        _ => None,
    }
}

fn parse_dict_float(reader: &mut Reader<'_>) -> Option<f64> {
    let mut buffer = [0_u8; FLOAT_STACK_LEN];
    let mut len = 0_usize;
    loop {
        let byte = reader.read_u8()?;
        let high = byte >> 4;
        if high == END_OF_FLOAT_FLAG {
            break;
        }
        len = push_float_nibble(high, len, &mut buffer)?;
        let low = byte & 0x0f;
        if low == END_OF_FLOAT_FLAG {
            break;
        }
        len = push_float_nibble(low, len, &mut buffer)?;
    }
    std::str::from_utf8(&buffer[..len]).ok()?.parse().ok()
}

fn push_float_nibble(nibble: u8, mut len: usize, buffer: &mut [u8]) -> Option<usize> {
    if len >= FLOAT_STACK_LEN {
        return None;
    }
    match nibble {
        0..=9 => buffer[len] = b'0' + nibble,
        10 => buffer[len] = b'.',
        11 => buffer[len] = b'E',
        12 => {
            if len + 1 >= FLOAT_STACK_LEN {
                return None;
            }
            buffer[len] = b'E';
            len += 1;
            buffer[len] = b'-';
        }
        14 => buffer[len] = b'-',
        _ => return None,
    }
    Some(len + 1)
}

fn skip_dict_number(b0: u8, reader: &mut Reader<'_>) -> Option<()> {
    match b0 {
        28 => reader.advance(2),
        29 => reader.advance(4),
        30 => {
            while !reader.at_end() {
                let byte = reader.read_u8()?;
                if (byte >> 4) == END_OF_FLOAT_FLAG || (byte & 0x0f) == END_OF_FLOAT_FLAG {
                    break;
                }
            }
            Some(())
        }
        32..=246 => Some(()),
        247..=254 => reader.advance(1),
        _ => None,
    }
}

struct ArgStack {
    data: [f32; MAX_ARGUMENTS_STACK_LEN],
    len: usize,
}

impl ArgStack {
    fn new() -> Self {
        Self {
            data: [0.0; MAX_ARGUMENTS_STACK_LEN],
            len: 0,
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn at(&self, index: usize) -> f32 {
        self.data[index]
    }

    fn clear(&mut self) {
        self.len = 0;
    }

    fn push(&mut self, value: f32) -> Result<(), CffOutlineError> {
        if self.len >= MAX_ARGUMENTS_STACK_LEN {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        self.data[self.len] = value;
        self.len += 1;
        Ok(())
    }

    fn pop(&mut self) -> f32 {
        self.len -= 1;
        self.data[self.len]
    }

    fn reverse(&mut self) {
        self.data[..self.len].reverse();
    }
}

struct CharStringContext<'a> {
    table: &'a CffTable,
    width: Option<f32>,
    stems_len: u32,
    has_endchar: bool,
    has_seac: bool,
    glyph_id: u16,
    local_subrs: Option<IndexSpan>,
}

struct CharStringParser<'a> {
    stack: ArgStack,
    builder: &'a mut dyn OutlineBuilder,
    x: f32,
    y: f32,
    has_move_to: bool,
    is_first_move_to: bool,
}

impl CharStringParser<'_> {
    fn finish_subpath_for_move(&mut self) {
        if self.is_first_move_to {
            self.is_first_move_to = false;
        } else {
            self.builder.close();
        }
        self.has_move_to = true;
    }

    fn require_move_to(&self) -> Result<(), CffOutlineError> {
        if self.has_move_to {
            Ok(())
        } else {
            Err(CffOutlineError::MissingMoveTo)
        }
    }

    fn move_to(&mut self, offset: usize) -> Result<(), CffOutlineError> {
        if self.stack.len() != offset + 2 {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        self.finish_subpath_for_move();
        self.x += self.stack.at(offset);
        self.y += self.stack.at(offset + 1);
        self.builder.move_to(self.x, self.y);
        self.stack.clear();
        Ok(())
    }

    fn h_move_to(&mut self, offset: usize) -> Result<(), CffOutlineError> {
        if self.stack.len() != offset + 1 {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        self.finish_subpath_for_move();
        self.x += self.stack.at(offset);
        self.builder.move_to(self.x, self.y);
        self.stack.clear();
        Ok(())
    }

    fn v_move_to(&mut self, offset: usize) -> Result<(), CffOutlineError> {
        if self.stack.len() != offset + 1 {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        self.finish_subpath_for_move();
        self.y += self.stack.at(offset);
        self.builder.move_to(self.x, self.y);
        self.stack.clear();
        Ok(())
    }

    fn line_to(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        if !self.stack.len().is_multiple_of(2) {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        let mut index = 0;
        while index < self.stack.len() {
            self.x += self.stack.at(index);
            self.y += self.stack.at(index + 1);
            self.builder.line_to(self.x, self.y);
            index += 2;
        }
        self.stack.clear();
        Ok(())
    }

    fn h_line_to(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        if self.stack.is_empty() {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        let mut index = 0;
        while index < self.stack.len() {
            self.x += self.stack.at(index);
            index += 1;
            self.builder.line_to(self.x, self.y);
            if index == self.stack.len() {
                break;
            }
            self.y += self.stack.at(index);
            index += 1;
            self.builder.line_to(self.x, self.y);
        }
        self.stack.clear();
        Ok(())
    }

    fn v_line_to(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        if self.stack.is_empty() {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        let mut index = 0;
        while index < self.stack.len() {
            self.y += self.stack.at(index);
            index += 1;
            self.builder.line_to(self.x, self.y);
            if index == self.stack.len() {
                break;
            }
            self.x += self.stack.at(index);
            index += 1;
            self.builder.line_to(self.x, self.y);
        }
        self.stack.clear();
        Ok(())
    }

    fn curve_step(&mut self, index: usize) {
        let x1 = self.x + self.stack.at(index);
        let y1 = self.y + self.stack.at(index + 1);
        let x2 = x1 + self.stack.at(index + 2);
        let y2 = y1 + self.stack.at(index + 3);
        self.x = x2 + self.stack.at(index + 4);
        self.y = y2 + self.stack.at(index + 5);
        self.builder.curve_to(x1, y1, x2, y2, self.x, self.y);
    }

    fn curve_to(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        if !self.stack.len().is_multiple_of(6) {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        let mut index = 0;
        while index < self.stack.len() {
            self.curve_step(index);
            index += 6;
        }
        self.stack.clear();
        Ok(())
    }

    fn curve_line(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        if self.stack.len() < 8 || !(self.stack.len() - 2).is_multiple_of(6) {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        let mut index = 0;
        while index < self.stack.len() - 2 {
            self.curve_step(index);
            index += 6;
        }
        self.x += self.stack.at(index);
        self.y += self.stack.at(index + 1);
        self.builder.line_to(self.x, self.y);
        self.stack.clear();
        Ok(())
    }

    fn line_curve(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        if self.stack.len() < 8 || !(self.stack.len() - 6).is_multiple_of(2) {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        let mut index = 0;
        while index < self.stack.len() - 6 {
            self.x += self.stack.at(index);
            self.y += self.stack.at(index + 1);
            self.builder.line_to(self.x, self.y);
            index += 2;
        }
        self.curve_step(index);
        self.stack.clear();
        Ok(())
    }

    fn hh_curve_to(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        let mut index = 0;
        if !self.stack.len().is_multiple_of(2) {
            self.y += self.stack.at(0);
            index += 1;
        }
        if !(self.stack.len() - index).is_multiple_of(4) {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        while index < self.stack.len() {
            let x1 = self.x + self.stack.at(index);
            let y1 = self.y;
            let x2 = x1 + self.stack.at(index + 1);
            let y2 = y1 + self.stack.at(index + 2);
            self.x = x2 + self.stack.at(index + 3);
            self.y = y2;
            self.builder.curve_to(x1, y1, x2, y2, self.x, self.y);
            index += 4;
        }
        self.stack.clear();
        Ok(())
    }

    fn vv_curve_to(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        let mut index = 0;
        if !self.stack.len().is_multiple_of(2) {
            self.x += self.stack.at(0);
            index += 1;
        }
        if !(self.stack.len() - index).is_multiple_of(4) {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        while index < self.stack.len() {
            let x1 = self.x;
            let y1 = self.y + self.stack.at(index);
            let x2 = x1 + self.stack.at(index + 1);
            let y2 = y1 + self.stack.at(index + 2);
            self.x = x2;
            self.y = y2 + self.stack.at(index + 3);
            self.builder.curve_to(x1, y1, x2, y2, self.x, self.y);
            index += 4;
        }
        self.stack.clear();
        Ok(())
    }

    fn hv_curve_to(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        if self.stack.len() < 4 {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        self.stack.reverse();
        while !self.stack.is_empty() {
            if self.stack.len() < 4 {
                return Err(CffOutlineError::InvalidArgumentsStackLength);
            }
            let x1 = self.x + self.stack.pop();
            let y1 = self.y;
            let x2 = x1 + self.stack.pop();
            let y2 = y1 + self.stack.pop();
            self.y = y2 + self.stack.pop();
            self.x = x2;
            if self.stack.len() == 1 {
                self.x += self.stack.pop();
            }
            self.builder.curve_to(x1, y1, x2, y2, self.x, self.y);
            if self.stack.is_empty() {
                break;
            }
            if self.stack.len() < 4 {
                return Err(CffOutlineError::InvalidArgumentsStackLength);
            }
            let x1 = self.x;
            let y1 = self.y + self.stack.pop();
            let x2 = x1 + self.stack.pop();
            let y2 = y1 + self.stack.pop();
            self.x = x2 + self.stack.pop();
            self.y = y2;
            if self.stack.len() == 1 {
                self.y += self.stack.pop();
            }
            self.builder.curve_to(x1, y1, x2, y2, self.x, self.y);
        }
        Ok(())
    }

    fn vh_curve_to(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        if self.stack.len() < 4 {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        self.stack.reverse();
        while !self.stack.is_empty() {
            if self.stack.len() < 4 {
                return Err(CffOutlineError::InvalidArgumentsStackLength);
            }
            let x1 = self.x;
            let y1 = self.y + self.stack.pop();
            let x2 = x1 + self.stack.pop();
            let y2 = y1 + self.stack.pop();
            self.x = x2 + self.stack.pop();
            self.y = y2;
            if self.stack.len() == 1 {
                self.y += self.stack.pop();
            }
            self.builder.curve_to(x1, y1, x2, y2, self.x, self.y);
            if self.stack.is_empty() {
                break;
            }
            if self.stack.len() < 4 {
                return Err(CffOutlineError::InvalidArgumentsStackLength);
            }
            let x1 = self.x + self.stack.pop();
            let y1 = self.y;
            let x2 = x1 + self.stack.pop();
            let y2 = y1 + self.stack.pop();
            self.y = y2 + self.stack.pop();
            self.x = x2;
            if self.stack.len() == 1 {
                self.x += self.stack.pop();
            }
            self.builder.curve_to(x1, y1, x2, y2, self.x, self.y);
        }
        Ok(())
    }

    fn flex(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        if self.stack.len() != 13 {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        let dx1 = self.x + self.stack.at(0);
        let dy1 = self.y + self.stack.at(1);
        let dx2 = dx1 + self.stack.at(2);
        let dy2 = dy1 + self.stack.at(3);
        let dx3 = dx2 + self.stack.at(4);
        let dy3 = dy2 + self.stack.at(5);
        let dx4 = dx3 + self.stack.at(6);
        let dy4 = dy3 + self.stack.at(7);
        let dx5 = dx4 + self.stack.at(8);
        let dy5 = dy4 + self.stack.at(9);
        self.x = dx5 + self.stack.at(10);
        self.y = dy5 + self.stack.at(11);
        self.builder.curve_to(dx1, dy1, dx2, dy2, dx3, dy3);
        self.builder.curve_to(dx4, dy4, dx5, dy5, self.x, self.y);
        self.stack.clear();
        Ok(())
    }

    fn flex1(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        if self.stack.len() != 11 {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        let dx1 = self.x + self.stack.at(0);
        let dy1 = self.y + self.stack.at(1);
        let dx2 = dx1 + self.stack.at(2);
        let dy2 = dy1 + self.stack.at(3);
        let dx3 = dx2 + self.stack.at(4);
        let dy3 = dy2 + self.stack.at(5);
        let dx4 = dx3 + self.stack.at(6);
        let dy4 = dy3 + self.stack.at(7);
        let dx5 = dx4 + self.stack.at(8);
        let dy5 = dy4 + self.stack.at(9);
        if (dx5 - self.x).abs() > (dy5 - self.y).abs() {
            self.x = dx5 + self.stack.at(10);
        } else {
            self.y = dy5 + self.stack.at(10);
        }
        self.builder.curve_to(dx1, dy1, dx2, dy2, dx3, dy3);
        self.builder.curve_to(dx4, dy4, dx5, dy5, self.x, self.y);
        self.stack.clear();
        Ok(())
    }

    fn hflex(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        if self.stack.len() != 7 {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        let dx1 = self.x + self.stack.at(0);
        let dy1 = self.y;
        let dx2 = dx1 + self.stack.at(1);
        let dy2 = dy1 + self.stack.at(2);
        let dx3 = dx2 + self.stack.at(3);
        let dy3 = dy2;
        let dx4 = dx3 + self.stack.at(4);
        let dy4 = dy2;
        let dx5 = dx4 + self.stack.at(5);
        let dy5 = self.y;
        self.x = dx5 + self.stack.at(6);
        self.builder.curve_to(dx1, dy1, dx2, dy2, dx3, dy3);
        self.builder.curve_to(dx4, dy4, dx5, dy5, self.x, self.y);
        self.stack.clear();
        Ok(())
    }

    fn hflex1(&mut self) -> Result<(), CffOutlineError> {
        self.require_move_to()?;
        if self.stack.len() != 9 {
            return Err(CffOutlineError::InvalidArgumentsStackLength);
        }
        let dx1 = self.x + self.stack.at(0);
        let dy1 = self.y + self.stack.at(1);
        let dx2 = dx1 + self.stack.at(2);
        let dy2 = dy1 + self.stack.at(3);
        let dx3 = dx2 + self.stack.at(4);
        let dy3 = dy2;
        let dx4 = dx3 + self.stack.at(5);
        let dy4 = dy2;
        let dx5 = dx4 + self.stack.at(6);
        let dy5 = dy4 + self.stack.at(7);
        self.x = dx5 + self.stack.at(8);
        self.builder.curve_to(dx1, dy1, dx2, dy2, dx3, dy3);
        self.builder.curve_to(dx4, dy4, dx5, dy5, self.x, self.y);
        self.stack.clear();
        Ok(())
    }
}

fn eval_char_string(
    ctx: &mut CharStringContext<'_>,
    char_string: &[u8],
    depth: u8,
    parser: &mut CharStringParser<'_>,
) -> Result<(), CffOutlineError> {
    let mut reader = Reader::new(char_string);
    while !reader.at_end() {
        let op = reader.read_u8().ok_or(CffOutlineError::ReadOutOfBounds)?;
        match op {
            0 | 2 | 9 | 13 | 15 | 16 | 17 => return Err(CffOutlineError::InvalidOperator),
            1 | 3 | 18 | 23 => {
                let len = if !parser.stack.len().is_multiple_of(2) && ctx.width.is_none() {
                    ctx.width = Some(parser.stack.at(0));
                    parser.stack.len() - 1
                } else {
                    parser.stack.len()
                };
                ctx.stems_len = ctx.stems_len.wrapping_add((len as u32) >> 1);
                parser.stack.clear();
            }
            4 => {
                let mut offset = 0;
                if parser.stack.len() == 2 {
                    offset = 1;
                    if ctx.width.is_none() {
                        ctx.width = Some(parser.stack.at(0));
                    }
                }
                parser.v_move_to(offset)?;
            }
            5 => parser.line_to()?,
            6 => parser.h_line_to()?,
            7 => parser.v_line_to()?,
            8 => parser.curve_to()?,
            10 => {
                if parser.stack.is_empty() {
                    return Err(CffOutlineError::InvalidArgumentsStackLength);
                }
                if depth == STACK_LIMIT {
                    return Err(CffOutlineError::NestingLimitReached);
                }
                if ctx.local_subrs.is_none()
                    && let FontKind::Cid(ref cid) = ctx.table.kind
                {
                    ctx.local_subrs = ctx.table.cid_local_subrs(cid, ctx.glyph_id);
                }
                let local_subrs = ctx.local_subrs.ok_or(CffOutlineError::NoLocalSubroutines)?;
                let index = subroutine_index(parser.stack.pop(), local_subrs.len())?;
                let subr = local_subrs
                    .get(&ctx.table.data, index)
                    .ok_or(CffOutlineError::InvalidSubroutineIndex)?;
                eval_char_string(ctx, subr, depth + 1, parser)?;
                if ctx.has_endchar && !ctx.has_seac {
                    if !reader.at_end() {
                        return Err(CffOutlineError::DataAfterEndChar);
                    }
                    break;
                }
            }
            11 => break,
            TWO_BYTE_OPERATOR_MARK => {
                let op2 = reader.read_u8().ok_or(CffOutlineError::ReadOutOfBounds)?;
                match op2 {
                    34 => parser.hflex()?,
                    35 => parser.flex()?,
                    36 => parser.hflex1()?,
                    37 => parser.flex1()?,
                    0 => {}
                    _ => return Err(CffOutlineError::UnsupportedOperator),
                }
            }
            14 => {
                if parser.stack.len() == 4 || (ctx.width.is_none() && parser.stack.len() == 5) {
                    let accent = seac_glyph_id(&ctx.table.charset, parser.stack.pop())
                        .ok_or(CffOutlineError::InvalidSeacCode)?;
                    let base = seac_glyph_id(&ctx.table.charset, parser.stack.pop())
                        .ok_or(CffOutlineError::InvalidSeacCode)?;
                    let dy = parser.stack.pop();
                    let dx = parser.stack.pop();
                    if ctx.width.is_none() && !parser.stack.is_empty() {
                        ctx.width = Some(parser.stack.pop());
                    }
                    ctx.has_seac = true;
                    if depth == STACK_LIMIT {
                        return Err(CffOutlineError::NestingLimitReached);
                    }
                    let base_data = ctx
                        .table
                        .char_strings
                        .get(&ctx.table.data, u32::from(base))
                        .ok_or(CffOutlineError::InvalidSeacCode)?;
                    eval_char_string(ctx, base_data, depth + 1, parser)?;
                    parser.x = dx;
                    parser.y = dy;
                    let accent_data = ctx
                        .table
                        .char_strings
                        .get(&ctx.table.data, u32::from(accent))
                        .ok_or(CffOutlineError::InvalidSeacCode)?;
                    eval_char_string(ctx, accent_data, depth + 1, parser)?;
                } else if parser.stack.len() == 1 && ctx.width.is_none() {
                    ctx.width = Some(parser.stack.pop());
                }
                if !parser.is_first_move_to {
                    parser.is_first_move_to = true;
                    parser.builder.close();
                }
                if !reader.at_end() {
                    return Err(CffOutlineError::DataAfterEndChar);
                }
                ctx.has_endchar = true;
                break;
            }
            19 | 20 => {
                let mut len = parser.stack.len();
                let first = if len > 0 { parser.stack.at(0) } else { 0.0 };
                parser.stack.clear();
                if !len.is_multiple_of(2) {
                    len -= 1;
                    if ctx.width.is_none() {
                        ctx.width = Some(first);
                    }
                }
                ctx.stems_len = ctx.stems_len.wrapping_add((len as u32) >> 1);
                let mask_bytes = usize::try_from((ctx.stems_len.wrapping_add(7)) >> 3)
                    .map_err(|_| CffOutlineError::ReadOutOfBounds)?;
                reader
                    .advance(mask_bytes)
                    .ok_or(CffOutlineError::ReadOutOfBounds)?;
            }
            21 => {
                let mut offset = 0;
                if parser.stack.len() == 3 {
                    offset = 1;
                    if ctx.width.is_none() {
                        ctx.width = Some(parser.stack.at(0));
                    }
                }
                parser.move_to(offset)?;
            }
            22 => {
                let mut offset = 0;
                if parser.stack.len() == 2 {
                    offset = 1;
                    if ctx.width.is_none() {
                        ctx.width = Some(parser.stack.at(0));
                    }
                }
                parser.h_move_to(offset)?;
            }
            24 => parser.curve_line()?,
            25 => parser.line_curve()?,
            26 => parser.vv_curve_to()?,
            27 => parser.hh_curve_to()?,
            28 => {
                let value = reader.read_i16().ok_or(CffOutlineError::ReadOutOfBounds)?;
                parser.stack.push(f32::from(value))?;
            }
            29 => {
                if parser.stack.is_empty() {
                    return Err(CffOutlineError::InvalidArgumentsStackLength);
                }
                if depth == STACK_LIMIT {
                    return Err(CffOutlineError::NestingLimitReached);
                }
                let index = subroutine_index(parser.stack.pop(), ctx.table.global_subrs.len())?;
                let subr = ctx
                    .table
                    .global_subrs
                    .get(&ctx.table.data, index)
                    .ok_or(CffOutlineError::InvalidSubroutineIndex)?;
                eval_char_string(ctx, subr, depth + 1, parser)?;
                if ctx.has_endchar && !ctx.has_seac {
                    if !reader.at_end() {
                        return Err(CffOutlineError::DataAfterEndChar);
                    }
                    break;
                }
            }
            30 => parser.vh_curve_to()?,
            31 => parser.hv_curve_to()?,
            32..=246 => parser.stack.push(f32::from(i16::from(op) - 139))?,
            247..=250 => {
                let b1 = reader.read_u8().ok_or(CffOutlineError::ReadOutOfBounds)?;
                parser
                    .stack
                    .push(f32::from((i16::from(op) - 247) * 256 + i16::from(b1) + 108))?;
            }
            251..=254 => {
                let b1 = reader.read_u8().ok_or(CffOutlineError::ReadOutOfBounds)?;
                parser.stack.push(f32::from(
                    -(i16::from(op) - 251) * 256 - i16::from(b1) - 108,
                ))?;
            }
            255 => {
                let value = reader.read_i32().ok_or(CffOutlineError::ReadOutOfBounds)?;
                parser.stack.push(value as f32 / 65536.0)?;
            }
        }
    }
    Ok(())
}

fn subroutine_index(operand: f32, len: u32) -> Result<u32, CffOutlineError> {
    if !operand.is_finite() || operand.fract() != 0.0 {
        return Err(CffOutlineError::InvalidSubroutineIndex);
    }
    if operand < f32::from(i16::MIN) * 65536.0 || operand > f32::from(i16::MAX) * 65536.0 {
        return Err(CffOutlineError::InvalidSubroutineIndex);
    }
    let bias = if len < 1240 {
        107_i32
    } else if len < 33900 {
        1131_i32
    } else {
        32768_i32
    };
    let index = (operand as i32)
        .checked_add(bias)
        .ok_or(CffOutlineError::InvalidSubroutineIndex)?;
    u32::try_from(index).map_err(|_| CffOutlineError::InvalidSubroutineIndex)
}

fn seac_glyph_id(charset: &Charset, operand: f32) -> Option<u16> {
    if !operand.is_finite() || operand.fract() != 0.0 || !(0.0..=255.0).contains(&operand) {
        return None;
    }
    let code = operand as u8;
    let sid = u16::from(STANDARD_ENCODING[usize::from(code)]);
    match charset {
        Charset::IsoAdobe => (code <= 228).then_some(sid),
        Charset::Expert | Charset::ExpertSubset => None,
        _ => charset.sid_to_gid(sid),
    }
}

#[rustfmt::skip]
const STANDARD_ENCODING: [u8; 256] = [
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      1,   2,   3,   4,   5,   6,   7,   8,   9,  10,  11,  12,  13,  14,  15,  16,
     17,  18,  19,  20,  21,  22,  23,  24,  25,  26,  27,  28,  29,  30,  31,  32,
     33,  34,  35,  36,  37,  38,  39,  40,  41,  42,  43,  44,  45,  46,  47,  48,
     49,  50,  51,  52,  53,  54,  55,  56,  57,  58,  59,  60,  61,  62,  63,  64,
     65,  66,  67,  68,  69,  70,  71,  72,  73,  74,  75,  76,  77,  78,  79,  80,
     81,  82,  83,  84,  85,  86,  87,  88,  89,  90,  91,  92,  93,  94,  95,   0,
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      0,  96,  97,  98,  99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110,
      0, 111, 112, 113, 114,   0, 115, 116, 117, 118, 119, 120, 121, 122,   0, 123,
      0, 124, 125, 126, 127, 128, 129, 130, 131,   0, 132, 133,   0, 134, 135, 136,
    137,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      0, 138,   0, 139,   0,   0,   0,   0, 140, 141, 142, 143,   0,   0,   0,   0,
      0, 144,   0,   0,   0, 145,   0,   0, 146, 147, 148, 149,   0,   0,   0,   0,
];

#[rustfmt::skip]
const EXPERT_ENCODING: &[u16] = &[
      0,    1,  229,  230,  231,  232,  233,  234,  235,  236,  237,  238,   13,   14,   15,   99,
    239,  240,  241,  242,  243,  244,  245,  246,  247,  248,   27,   28,  249,  250,  251,  252,
    253,  254,  255,  256,  257,  258,  259,  260,  261,  262,  263,  264,  265,  266,  109,  110,
    267,  268,  269,  270,  271,  272,  273,  274,  275,  276,  277,  278,  279,  280,  281,  282,
    283,  284,  285,  286,  287,  288,  289,  290,  291,  292,  293,  294,  295,  296,  297,  298,
    299,  300,  301,  302,  303,  304,  305,  306,  307,  308,  309,  310,  311,  312,  313,  314,
    315,  316,  317,  318,  158,  155,  163,  319,  320,  321,  322,  323,  324,  325,  326,  150,
    164,  169,  327,  328,  329,  330,  331,  332,  333,  334,  335,  336,  337,  338,  339,  340,
    341,  342,  343,  344,  345,  346,  347,  348,  349,  350,  351,  352,  353,  354,  355,  356,
    357,  358,  359,  360,  361,  362,  363,  364,  365,  366,  367,  368,  369,  370,  371,  372,
    373,  374,  375,  376,  377,  378,
];

#[rustfmt::skip]
const EXPERT_SUBSET_ENCODING: &[u16] = &[
      0,    1,  231,  232,  235,  236,  237,  238,   13,   14,   15,   99,  239,  240,  241,  242,
    243,  244,  245,  246,  247,  248,   27,   28,  249,  250,  251,  253,  254,  255,  256,  257,
    258,  259,  260,  261,  262,  263,  264,  265,  266,  109,  110,  267,  268,  269,  270,  272,
    300,  301,  302,  305,  314,  315,  158,  155,  163,  320,  321,  322,  323,  324,  325,  326,
    150,  164,  169,  327,  328,  329,  330,  331,  332,  333,  334,  335,  336,  337,  338,  339,
    340,  341,  342,  343,  344,  345,  346,
];

const STANDARD_NAMES: &[&str] = &[
    ".notdef",
    "space",
    "exclam",
    "quotedbl",
    "numbersign",
    "dollar",
    "percent",
    "ampersand",
    "quoteright",
    "parenleft",
    "parenright",
    "asterisk",
    "plus",
    "comma",
    "hyphen",
    "period",
    "slash",
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "colon",
    "semicolon",
    "less",
    "equal",
    "greater",
    "question",
    "at",
    "A",
    "B",
    "C",
    "D",
    "E",
    "F",
    "G",
    "H",
    "I",
    "J",
    "K",
    "L",
    "M",
    "N",
    "O",
    "P",
    "Q",
    "R",
    "S",
    "T",
    "U",
    "V",
    "W",
    "X",
    "Y",
    "Z",
    "bracketleft",
    "backslash",
    "bracketright",
    "asciicircum",
    "underscore",
    "quoteleft",
    "a",
    "b",
    "c",
    "d",
    "e",
    "f",
    "g",
    "h",
    "i",
    "j",
    "k",
    "l",
    "m",
    "n",
    "o",
    "p",
    "q",
    "r",
    "s",
    "t",
    "u",
    "v",
    "w",
    "x",
    "y",
    "z",
    "braceleft",
    "bar",
    "braceright",
    "asciitilde",
    "exclamdown",
    "cent",
    "sterling",
    "fraction",
    "yen",
    "florin",
    "section",
    "currency",
    "quotesingle",
    "quotedblleft",
    "guillemotleft",
    "guilsinglleft",
    "guilsinglright",
    "fi",
    "fl",
    "endash",
    "dagger",
    "daggerdbl",
    "periodcentered",
    "paragraph",
    "bullet",
    "quotesinglbase",
    "quotedblbase",
    "quotedblright",
    "guillemotright",
    "ellipsis",
    "perthousand",
    "questiondown",
    "grave",
    "acute",
    "circumflex",
    "tilde",
    "macron",
    "breve",
    "dotaccent",
    "dieresis",
    "ring",
    "cedilla",
    "hungarumlaut",
    "ogonek",
    "caron",
    "emdash",
    "AE",
    "ordfeminine",
    "Lslash",
    "Oslash",
    "OE",
    "ordmasculine",
    "ae",
    "dotlessi",
    "lslash",
    "oslash",
    "oe",
    "germandbls",
    "onesuperior",
    "logicalnot",
    "mu",
    "trademark",
    "Eth",
    "onehalf",
    "plusminus",
    "Thorn",
    "onequarter",
    "divide",
    "brokenbar",
    "degree",
    "thorn",
    "threequarters",
    "twosuperior",
    "registered",
    "minus",
    "eth",
    "multiply",
    "threesuperior",
    "copyright",
    "Aacute",
    "Acircumflex",
    "Adieresis",
    "Agrave",
    "Aring",
    "Atilde",
    "Ccedilla",
    "Eacute",
    "Ecircumflex",
    "Edieresis",
    "Egrave",
    "Iacute",
    "Icircumflex",
    "Idieresis",
    "Igrave",
    "Ntilde",
    "Oacute",
    "Ocircumflex",
    "Odieresis",
    "Ograve",
    "Otilde",
    "Scaron",
    "Uacute",
    "Ucircumflex",
    "Udieresis",
    "Ugrave",
    "Yacute",
    "Ydieresis",
    "Zcaron",
    "aacute",
    "acircumflex",
    "adieresis",
    "agrave",
    "aring",
    "atilde",
    "ccedilla",
    "eacute",
    "ecircumflex",
    "edieresis",
    "egrave",
    "iacute",
    "icircumflex",
    "idieresis",
    "igrave",
    "ntilde",
    "oacute",
    "ocircumflex",
    "odieresis",
    "ograve",
    "otilde",
    "scaron",
    "uacute",
    "ucircumflex",
    "udieresis",
    "ugrave",
    "yacute",
    "ydieresis",
    "zcaron",
    "exclamsmall",
    "Hungarumlautsmall",
    "dollaroldstyle",
    "dollarsuperior",
    "ampersandsmall",
    "Acutesmall",
    "parenleftsuperior",
    "parenrightsuperior",
    "twodotenleader",
    "onedotenleader",
    "zerooldstyle",
    "oneoldstyle",
    "twooldstyle",
    "threeoldstyle",
    "fouroldstyle",
    "fiveoldstyle",
    "sixoldstyle",
    "sevenoldstyle",
    "eightoldstyle",
    "nineoldstyle",
    "commasuperior",
    "threequartersemdash",
    "periodsuperior",
    "questionsmall",
    "asuperior",
    "bsuperior",
    "centsuperior",
    "dsuperior",
    "esuperior",
    "isuperior",
    "lsuperior",
    "msuperior",
    "nsuperior",
    "osuperior",
    "rsuperior",
    "ssuperior",
    "tsuperior",
    "ff",
    "ffi",
    "ffl",
    "parenleftinferior",
    "parenrightinferior",
    "Circumflexsmall",
    "hyphensuperior",
    "Gravesmall",
    "Asmall",
    "Bsmall",
    "Csmall",
    "Dsmall",
    "Esmall",
    "Fsmall",
    "Gsmall",
    "Hsmall",
    "Ismall",
    "Jsmall",
    "Ksmall",
    "Lsmall",
    "Msmall",
    "Nsmall",
    "Osmall",
    "Psmall",
    "Qsmall",
    "Rsmall",
    "Ssmall",
    "Tsmall",
    "Usmall",
    "Vsmall",
    "Wsmall",
    "Xsmall",
    "Ysmall",
    "Zsmall",
    "colonmonetary",
    "onefitted",
    "rupiah",
    "Tildesmall",
    "exclamdownsmall",
    "centoldstyle",
    "Lslashsmall",
    "Scaronsmall",
    "Zcaronsmall",
    "Dieresissmall",
    "Brevesmall",
    "Caronsmall",
    "Dotaccentsmall",
    "Macronsmall",
    "figuredash",
    "hypheninferior",
    "Ogoneksmall",
    "Ringsmall",
    "Cedillasmall",
    "questiondownsmall",
    "oneeighth",
    "threeeighths",
    "fiveeighths",
    "seveneighths",
    "onethird",
    "twothirds",
    "zerosuperior",
    "foursuperior",
    "fivesuperior",
    "sixsuperior",
    "sevensuperior",
    "eightsuperior",
    "ninesuperior",
    "zeroinferior",
    "oneinferior",
    "twoinferior",
    "threeinferior",
    "fourinferior",
    "fiveinferior",
    "sixinferior",
    "seveninferior",
    "eightinferior",
    "nineinferior",
    "centinferior",
    "dollarinferior",
    "periodinferior",
    "commainferior",
    "Agravesmall",
    "Aacutesmall",
    "Acircumflexsmall",
    "Atildesmall",
    "Adieresissmall",
    "Aringsmall",
    "AEsmall",
    "Ccedillasmall",
    "Egravesmall",
    "Eacutesmall",
    "Ecircumflexsmall",
    "Edieresissmall",
    "Igravesmall",
    "Iacutesmall",
    "Icircumflexsmall",
    "Idieresissmall",
    "Ethsmall",
    "Ntildesmall",
    "Ogravesmall",
    "Oacutesmall",
    "Ocircumflexsmall",
    "Otildesmall",
    "Odieresissmall",
    "OEsmall",
    "Oslashsmall",
    "Ugravesmall",
    "Uacutesmall",
    "Ucircumflexsmall",
    "Udieresissmall",
    "Yacutesmall",
    "Thornsmall",
    "Ydieresissmall",
    "001.000",
    "001.001",
    "001.002",
    "001.003",
    "Black",
    "Bold",
    "Book",
    "Light",
    "Medium",
    "Regular",
    "Roman",
    "Semibold",
];
