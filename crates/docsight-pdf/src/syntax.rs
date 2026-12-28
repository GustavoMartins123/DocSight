use docsight_core::{
    BufWindowReader, ByteSource, DEFAULT_IO_WINDOW_BYTES, DocsightError, SliceSource,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Cursor, Read};
use std::sync::Arc;

#[cfg(test)]
const MAX_OBJECTS: usize = 100_000;
const MAX_DEPTH: usize = 64;
const RANGE_COMPARE_CHUNK_BYTES: usize = 1024;

pub(crate) const MAX_DICTIONARY_NORMALIZATIONS: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum SyntaxOrigin {
    File,
    ObjectStream(u32),
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct DictionaryNormalization {
    pub origin: SyntaxOrigin,
    pub object: Option<ObjectRef>,
    pub dictionary_offset: usize,
    pub first_key_offset: usize,
    pub repeated_key_offset: usize,
    pub key: String,
}

pub(crate) type Normalizations = RefCell<BTreeSet<DictionaryNormalization>>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Real(f32),
    Name(String),
    String(Vec<u8>),
    Array(Vec<Value>),
    Dict(BTreeMap<String, Value>),
    Ref(ObjectRef),
    Stream(StreamValue),
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct ObjectRef {
    pub number: u32,
    pub generation: u16,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum StreamData {
    Source { offset: u64, len: u64 },
    Owned(Vec<u8>),
}

pub(crate) enum StreamReader<'a> {
    Source(BufWindowReader),
    Bytes(Cursor<&'a [u8]>),
}

impl Read for StreamReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Source(reader) => reader.read(buf),
            Self::Bytes(cursor) => cursor.read(buf),
        }
    }
}

impl StreamData {
    pub(crate) fn open_reader<'a>(
        &'a self,
        source: &Arc<dyn ByteSource>,
    ) -> Result<StreamReader<'a>, DocsightError> {
        match self {
            Self::Source { offset, len } => {
                let slice = SliceSource::new(Arc::clone(source), *offset, *len)
                    .map_err(|_| malformed("stream slice extends beyond the document"))?;
                Ok(StreamReader::Source(BufWindowReader::new(Arc::new(slice))))
            }
            Self::Owned(bytes) => Ok(StreamReader::Bytes(Cursor::new(bytes.as_slice()))),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_source(&self) -> bool {
        matches!(self, Self::Source { .. })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StreamValue {
    pub dict: BTreeMap<String, Value>,
    pub data: StreamData,
    pub decrypt_ref: Option<ObjectRef>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum XrefEntry {
    Offset(u64),
    Compressed { stream: u32, index: u32 },
}

pub(crate) struct Xref {
    pub entries: BTreeMap<ObjectRef, XrefEntry>,
    pub trailer: BTreeMap<String, Value>,
    pub normalizations: Normalizations,
}

struct XrefSection {
    entries: BTreeMap<ObjectRef, XrefEntry>,
    trailer: BTreeMap<String, Value>,
    prev: Option<u64>,
    hybrid: Option<u64>,
}

fn read_exact_source(
    source: &dyn ByteSource,
    offset: u64,
    buf: &mut [u8],
) -> Result<(), DocsightError> {
    source
        .read_exact_at(offset, buf)
        .map_err(|error| DocsightError::Io {
            path: source
                .path()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| std::path::PathBuf::from("<pdf-source>")),
            source: error,
        })
}

fn rfind_marker(
    source: &dyn ByteSource,
    end_offset: u64,
    marker: &[u8],
) -> Result<Option<u64>, DocsightError> {
    let marker_len = marker.len() as u64;
    if marker.is_empty() || end_offset < marker_len {
        return Ok(None);
    }
    let window_cap = DEFAULT_IO_WINDOW_BYTES;
    let overlap = marker_len.saturating_sub(1);
    let mut buf = vec![0_u8; window_cap.saturating_add(overlap as usize)];
    let mut hi = end_offset;
    while hi > 0 {
        let lo = hi.saturating_sub(window_cap as u64);
        let read_end = hi.saturating_add(overlap).min(end_offset);
        let read_len = usize::try_from(read_end - lo)
            .map_err(|_| malformed("PDF tail scan window overflow"))?;
        read_exact_source(source, lo, &mut buf[..read_len])?;
        if let Some(rel) = buf[..read_len]
            .windows(marker.len())
            .rposition(|window| window == marker)
        {
            return Ok(Some(lo + rel as u64));
        }
        if lo == 0 {
            break;
        }
        hi = lo;
    }
    Ok(None)
}

fn verify_trailing_space(source: &dyn ByteSource, start: u64) -> Result<(), DocsightError> {
    let total = source.len();
    let mut pos = start;
    let mut buf = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
    while pos < total {
        let take = usize::try_from((total - pos).min(buf.len() as u64))
            .map_err(|_| malformed("PDF tail scan window overflow"))?;
        read_exact_source(source, pos, &mut buf[..take])?;
        if buf[..take].iter().any(|byte| !is_space(*byte)) {
            return Err(malformed("unexpected bytes after PDF end marker"));
        }
        pos += take as u64;
    }
    Ok(())
}

pub(crate) fn parse_xref_with_cursor(
    cursor: &mut WindowCursor,
    max_objects: usize,
) -> Result<Xref, DocsightError> {
    let source = Arc::clone(&cursor.source);
    let total_len = source.len();
    if total_len < 9 {
        return Err(malformed("missing PDF header"));
    }
    let mut header = [0_u8; 9];
    read_exact_source(&*source, 0, &mut header)?;
    let valid_v1 = header.starts_with(b"%PDF-1.") && header[7].is_ascii_digit();
    let valid_v2 = header.starts_with(b"%PDF-2.0");
    if !(valid_v1 || valid_v2) || !matches!(header[8], b'\r' | b'\n') {
        return Err(malformed("missing PDF header"));
    }
    let eof_marker = b"%%EOF";
    let eof_offset = rfind_marker(&*source, total_len, eof_marker)?
        .ok_or_else(|| malformed("missing PDF end marker"))?;
    verify_trailing_space(&*source, eof_offset + eof_marker.len() as u64)?;
    let marker = b"startxref";
    let marker_offset = rfind_marker(&*source, eof_offset, marker)?
        .ok_or_else(|| malformed("missing startxref"))?;
    let normalizations = Normalizations::default();
    cursor.clear_error();
    let mut start_parser = Parser::from_cursor(
        cursor,
        marker_offset + marker.len() as u64,
        &normalizations,
        max_objects,
    );
    let xref_offset = start_parser.parse_u64()?;
    if xref_offset >= total_len {
        return Err(malformed("startxref points outside the document"));
    }

    let mut entries: BTreeMap<ObjectRef, XrefEntry> = BTreeMap::new();
    let mut trailer: Option<BTreeMap<String, Value>> = None;
    let mut visited = BTreeSet::new();
    let mut next = Some(xref_offset);
    while let Some(offset) = next {
        if !visited.insert(offset) {
            return Err(malformed("PDF xref chain revisits the same section"));
        }
        let section = parse_xref_section(cursor, &source, offset, &normalizations, max_objects)?;
        merge_xref_entries(&mut entries, section.entries, max_objects)?;
        if let Some(hybrid) = section.hybrid
            && visited.insert(hybrid)
        {
            let stream = parse_xref_section(cursor, &source, hybrid, &normalizations, max_objects)?;
            merge_xref_entries(&mut entries, stream.entries, max_objects)?;
        }
        if trailer.is_none() {
            trailer = Some(section.trailer);
        }
        next = section.prev;
    }

    let trailer = trailer.ok_or_else(|| malformed("PDF has no trailer"))?;
    match trailer.get("Size") {
        Some(Value::Int(size)) if *size >= 0 => {
            if (*size as u64) > max_objects as u64 {
                return Err(xref_limit_with(max_objects));
            }
        }
        _ => return Err(malformed("trailer has no valid Size")),
    }
    Ok(Xref {
        entries,
        trailer,
        normalizations,
    })
}

#[cfg(test)]
pub(crate) fn parse_xref_from_source(
    source: Arc<dyn ByteSource>,
    max_objects: usize,
) -> Result<Xref, DocsightError> {
    let mut cursor = WindowCursor::new(source);
    parse_xref_with_cursor(&mut cursor, max_objects)
}

fn merge_xref_entries(
    into: &mut BTreeMap<ObjectRef, XrefEntry>,
    from: BTreeMap<ObjectRef, XrefEntry>,
    max_objects: usize,
) -> Result<(), DocsightError> {
    for (reference, entry) in from {
        if into.len() >= max_objects && !into.contains_key(&reference) {
            return Err(xref_limit_with(max_objects));
        }
        into.entry(reference).or_insert(entry);
    }
    Ok(())
}

fn parse_xref_section(
    cursor: &mut WindowCursor,
    source: &Arc<dyn ByteSource>,
    offset: u64,
    normalizations: &Normalizations,
    max_objects: usize,
) -> Result<XrefSection, DocsightError> {
    if offset >= source.len() {
        return Err(malformed("xref section points outside the document"));
    }
    cursor.clear_error();
    {
        let mut parser = Parser::from_cursor(cursor, offset, normalizations, max_objects);
        if parser.consume_keyword(b"xref") {
            return parse_xref_table(parser, source.len());
        }
    }
    if let Some(error) = cursor.io_error.take() {
        return Err(error);
    }
    parse_xref_stream(cursor, source, offset, normalizations, max_objects)
}

fn parse_xref_table(mut parser: Parser<'_>, total_len: u64) -> Result<XrefSection, DocsightError> {
    let mut entries = BTreeMap::new();
    let max_objects = parser.max_objects;
    loop {
        parser.skip_space_and_comments();
        if parser.consume_keyword(b"trailer") {
            break;
        }
        let first = parser.parse_u32()?;
        let count = parser.parse_usize()?;
        let projected = entries
            .len()
            .checked_add(count)
            .ok_or_else(|| xref_limit_with(max_objects))?;
        if count > max_objects || projected > max_objects {
            return Err(xref_limit_with(max_objects));
        }
        for index in 0..count {
            let offset = parser.parse_u64()?;
            let generation = parser.parse_u16()?;
            let status = parser.read_word()?;
            if status == b"n" {
                let index = u32::try_from(index).map_err(|_| xref_limit_with(max_objects))?;
                let number = first
                    .checked_add(index)
                    .ok_or_else(|| malformed("xref object number overflow"))?;
                if offset >= total_len {
                    return Err(malformed("xref entry points outside the document"));
                }
                if entries
                    .insert(ObjectRef { number, generation }, XrefEntry::Offset(offset))
                    .is_some()
                {
                    return Err(malformed("duplicate PDF xref entry"));
                }
            } else if status != b"f" {
                return Err(malformed("invalid xref entry status"));
            }
        }
    }
    let trailer = match parser.parse_value(0)? {
        Value::Dict(dict) => dict,
        _ => return Err(malformed("trailer must be a dictionary")),
    };
    let prev = section_offset(&trailer, "Prev", total_len)?;
    let hybrid = section_offset(&trailer, "XRefStm", total_len)?;
    Ok(XrefSection {
        entries,
        trailer,
        prev,
        hybrid,
    })
}

fn parse_xref_stream(
    cursor: &mut WindowCursor,
    source: &Arc<dyn ByteSource>,
    offset: u64,
    normalizations: &Normalizations,
    max_objects: usize,
) -> Result<XrefSection, DocsightError> {
    cursor.clear_error();
    let mut parser = Parser::from_cursor(cursor, offset, normalizations, max_objects);
    let number = parser.parse_u32()?;
    let generation = parser.parse_u16()?;
    parser.object = Some(ObjectRef { number, generation });
    parser.require_keyword(b"obj")?;
    let value = parser.parse_value(0)?;
    let Value::Stream(stream) = value else {
        return Err(malformed(
            "startxref does not point at an xref table or stream",
        ));
    };
    if !matches!(stream.dict.get("Type"), Some(Value::Name(name)) if name == "XRef") {
        return Err(malformed("cross-reference stream is not of type XRef"));
    }
    let data = crate::filters::decode_stream_from_source(&stream, source)?;
    let total_len = source.len();

    let widths = match stream.dict.get("W") {
        Some(Value::Array(values)) if (1..=8).contains(&values.len()) => values
            .iter()
            .map(|value| match value {
                Value::Int(width) if (0..=8).contains(width) => Ok(*width as usize),
                _ => Err(malformed("xref stream W entry must be a small integer")),
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(malformed("xref stream has no valid W array")),
    };
    let record_width: usize = widths.iter().sum();
    if record_width == 0 {
        return Err(malformed("xref stream records must not be empty"));
    }

    let size = match stream.dict.get("Size") {
        Some(Value::Int(size)) if *size >= 0 => {
            if (*size as u64) > max_objects as u64 {
                return Err(xref_limit_with(max_objects));
            }
            *size as u32
        }
        _ => return Err(malformed("xref stream has no valid Size")),
    };
    let index: Vec<(u32, usize)> = match stream.dict.get("Index") {
        None => vec![(0, size as usize)],
        Some(Value::Array(values)) if values.len().is_multiple_of(2) => values
            .chunks(2)
            .map(|pair| match (&pair[0], &pair[1]) {
                (Value::Int(start), Value::Int(count))
                    if *start >= 0 && *count >= 0 && *start <= u32::MAX as i64 =>
                {
                    if (*count as u64) > max_objects as u64 {
                        return Err(xref_limit_with(max_objects));
                    }
                    Ok((*start as u32, *count as usize))
                }
                _ => Err(malformed("xref stream Index entry is out of range")),
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(malformed("xref stream has no valid Index array")),
    };

    let mut entries = BTreeMap::new();
    let mut cursor = 0_usize;
    for (start, count) in index {
        if count > max_objects || entries.len().saturating_add(count) > max_objects {
            return Err(xref_limit_with(max_objects));
        }
        for position in 0..count {
            let end = cursor
                .checked_add(record_width)
                .ok_or_else(|| malformed("xref stream record overflow"))?;
            if end > data.len() {
                return Err(malformed("xref stream is shorter than its Index declares"));
            }
            let record = &data[cursor..end];
            cursor = end;
            let mut fields = [1_u64, 0, 0];
            let mut field_cursor = 0_usize;
            for (slot, width) in widths.iter().enumerate().take(3) {
                if *width == 0 {
                    field_cursor += width;
                    continue;
                }
                let mut value = 0_u64;
                for byte in &record[field_cursor..field_cursor + width] {
                    value = (value << 8) | u64::from(*byte);
                }
                fields[slot] = value;
                field_cursor += width;
            }
            let position = u32::try_from(position).map_err(|_| xref_limit_with(max_objects))?;
            let number = match start.checked_add(position) {
                Some(number) => number,
                None => return Err(malformed("xref stream object number overflow")),
            };
            match fields[0] {
                0 => {}
                1 => {
                    let offset = fields[1];
                    if offset >= total_len {
                        return Err(malformed("xref stream entry points outside the document"));
                    }
                    let generation = u16::try_from(fields[2])
                        .map_err(|_| malformed("xref stream generation is out of range"))?;
                    entries.insert(ObjectRef { number, generation }, XrefEntry::Offset(offset));
                }
                2 => {
                    let container = u32::try_from(fields[1])
                        .map_err(|_| malformed("object stream number is out of range"))?;
                    let position = u32::try_from(fields[2])
                        .map_err(|_| malformed("object stream index is out of range"))?;
                    entries.insert(
                        ObjectRef {
                            number,
                            generation: 0,
                        },
                        XrefEntry::Compressed {
                            stream: container,
                            index: position,
                        },
                    );
                }
                other => {
                    return Err(malformed(format!("unknown xref stream entry type {other}")));
                }
            }
        }
    }

    let prev = section_offset(&stream.dict, "Prev", total_len)?;
    Ok(XrefSection {
        entries,
        trailer: stream.dict,
        prev,
        hybrid: None,
    })
}

fn section_offset(
    dict: &BTreeMap<String, Value>,
    key: &str,
    total_len: u64,
) -> Result<Option<u64>, DocsightError> {
    match dict.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Int(offset)) if *offset >= 0 => {
            let offset = *offset as u64;
            if offset >= total_len {
                return Err(malformed(format!("{key} points outside the document")));
            }
            Ok(Some(offset))
        }
        _ => Err(malformed(format!("{key} must be a byte offset"))),
    }
}

pub(crate) fn parse_object_stream_index_with_limit(
    data: &[u8],
    count: usize,
    first: usize,
    max_objects: usize,
) -> Result<Vec<(u32, usize)>, DocsightError> {
    if count > max_objects {
        return Err(xref_limit_with(max_objects));
    }
    let normalizations = Normalizations::default();
    let mut parser = Parser::from_slice(data, 0, &normalizations, max_objects);
    let mut index = Vec::with_capacity(count);
    for _ in 0..count {
        let number = parser.parse_u32()?;
        let offset = parser.parse_usize()?;
        if parser.cursor > first as u64 {
            return Err(malformed("object stream index runs past its First offset"));
        }
        let start = first
            .checked_add(offset)
            .ok_or_else(|| malformed("object stream offset overflow"))?;
        if start >= data.len() {
            return Err(malformed("object stream entry points outside the stream"));
        }
        index.push((number, start));
    }
    Ok(index)
}

#[cfg(test)]
pub(crate) fn parse_object_stream_value(
    data: &[u8],
    offset: usize,
    container: u32,
    reference: ObjectRef,
    normalizations: &Normalizations,
) -> Result<Value, DocsightError> {
    parse_object_stream_value_with_limit(
        data,
        offset,
        container,
        reference,
        normalizations,
        MAX_OBJECTS,
    )
}

pub(crate) fn parse_object_stream_value_with_limit(
    data: &[u8],
    offset: usize,
    container: u32,
    reference: ObjectRef,
    normalizations: &Normalizations,
    max_objects: usize,
) -> Result<Value, DocsightError> {
    let mut parser = Parser::from_slice(data, offset as u64, normalizations, max_objects);
    parser.origin = SyntaxOrigin::ObjectStream(container);
    parser.object = Some(reference);
    let value = parser.parse_value(0)?;
    if matches!(value, Value::Stream(_)) {
        return Err(malformed("object streams must not contain stream objects"));
    }
    Ok(value)
}

pub(crate) fn parse_object_from_cursor_with_limit(
    cursor: &mut WindowCursor,
    offset: u64,
    expected: ObjectRef,
    entries: &BTreeMap<ObjectRef, XrefEntry>,
    normalizations: &Normalizations,
    max_objects: usize,
) -> Result<Value, DocsightError> {
    cursor.clear_error();
    let mut parser =
        Parser::from_cursor_with_entries(cursor, offset, entries, normalizations, max_objects);
    parser.object = Some(expected);
    let number = parser.parse_u32()?;
    let generation = parser.parse_u16()?;
    if number != expected.number || generation != expected.generation {
        return Err(malformed(
            "xref entry does not match indirect object header",
        ));
    }
    parser.require_keyword(b"obj")?;
    let value = parser.parse_value(0)?;
    parser.require_keyword(b"endobj")?;
    Ok(value)
}

pub(crate) struct WindowCursor {
    source: Arc<dyn ByteSource>,
    len: u64,
    window: Vec<u8>,
    window_start: u64,
    filled: usize,
    io_error: Option<DocsightError>,
    #[cfg(test)]
    refills: usize,
}

impl WindowCursor {
    pub(crate) fn new(source: Arc<dyn ByteSource>) -> Self {
        let len = source.len();
        Self {
            source,
            len,
            window: Vec::new(),
            window_start: 0,
            filled: 0,
            io_error: None,
            #[cfg(test)]
            refills: 0,
        }
    }

    pub(crate) fn clear_error(&mut self) {
        self.io_error = None;
    }

    #[cfg(test)]
    pub(crate) fn refills(&self) -> usize {
        self.refills
    }

    fn refill(&mut self, pos: u64) -> bool {
        if pos >= self.len {
            return false;
        }
        if self.window.is_empty() {
            let cap = DEFAULT_IO_WINDOW_BYTES.min(self.len.max(1) as usize);
            self.window.resize(cap, 0);
        }
        let max_len = (self.len - pos).min(self.window.len() as u64) as usize;
        loop {
            match self.source.read_at(pos, &mut self.window[..max_len]) {
                Ok(0) => return false,
                Ok(read) => {
                    self.window_start = pos;
                    self.filled = read;
                    #[cfg(test)]
                    {
                        self.refills += 1;
                    }
                    return true;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    self.io_error = Some(DocsightError::Io {
                        path: self
                            .source
                            .path()
                            .map(std::path::Path::to_path_buf)
                            .unwrap_or_else(|| std::path::PathBuf::from("<pdf-source>")),
                        source: error,
                    });
                    return false;
                }
            }
        }
    }

    fn byte_at(&mut self, pos: u64) -> Option<u8> {
        if pos >= self.len {
            return None;
        }
        let window_end = self.window_start.saturating_add(self.filled as u64);
        if self.filled > 0 && pos >= self.window_start && pos < window_end {
            return Some(self.window[(pos - self.window_start) as usize]);
        }
        if !self.refill(pos) {
            return None;
        }
        Some(self.window[0])
    }

    fn ranges_equal(
        &self,
        a_start: u64,
        a_end: u64,
        b_start: u64,
        b_end: u64,
    ) -> Result<bool, DocsightError> {
        let len_a = a_end
            .checked_sub(a_start)
            .ok_or_else(|| malformed("range underflow"))?;
        let len_b = b_end
            .checked_sub(b_start)
            .ok_or_else(|| malformed("range underflow"))?;
        if len_a != len_b {
            return Ok(false);
        }
        let mut buf_a = [0_u8; RANGE_COMPARE_CHUNK_BYTES];
        let mut buf_b = [0_u8; RANGE_COMPARE_CHUNK_BYTES];
        let mut offset = 0_u64;
        while offset < len_a {
            let take = (len_a - offset).min(RANGE_COMPARE_CHUNK_BYTES as u64) as usize;
            read_exact_source(&*self.source, a_start + offset, &mut buf_a[..take])?;
            read_exact_source(&*self.source, b_start + offset, &mut buf_b[..take])?;
            if buf_a[..take] != buf_b[..take] {
                return Ok(false);
            }
            offset += take as u64;
        }
        Ok(true)
    }
}

enum ParserInput<'a> {
    Slice(&'a [u8]),
    Cursor(&'a mut WindowCursor),
}

impl ParserInput<'_> {
    fn len(&self) -> u64 {
        match self {
            Self::Slice(slice) => slice.len() as u64,
            Self::Cursor(cursor) => cursor.len,
        }
    }

    fn byte_at(&mut self, pos: u64) -> Option<u8> {
        match self {
            Self::Slice(slice) => usize::try_from(pos)
                .ok()
                .and_then(|idx| slice.get(idx).copied()),
            Self::Cursor(cursor) => cursor.byte_at(pos),
        }
    }

    fn take_io_error(&mut self) -> Option<DocsightError> {
        match self {
            Self::Slice(_) => None,
            Self::Cursor(cursor) => cursor.io_error.take(),
        }
    }

    fn ranges_equal(
        &self,
        a_start: u64,
        a_end: u64,
        b_start: u64,
        b_end: u64,
    ) -> Result<bool, DocsightError> {
        match self {
            Self::Slice(slice) => {
                let a = slice
                    .get(
                        usize::try_from(a_start).map_err(|_| malformed("range overflow"))?
                            ..usize::try_from(a_end).map_err(|_| malformed("range overflow"))?,
                    )
                    .ok_or_else(|| malformed("range out of bounds"))?;
                let b = slice
                    .get(
                        usize::try_from(b_start).map_err(|_| malformed("range overflow"))?
                            ..usize::try_from(b_end).map_err(|_| malformed("range overflow"))?,
                    )
                    .ok_or_else(|| malformed("range out of bounds"))?;
                Ok(a == b)
            }
            Self::Cursor(cursor) => cursor.ranges_equal(a_start, a_end, b_start, b_end),
        }
    }

    fn make_stream_data(&self, offset: u64, len: u64) -> Result<StreamData, DocsightError> {
        match self {
            Self::Cursor(_) => Ok(StreamData::Source { offset, len }),
            Self::Slice(slice) => {
                let start =
                    usize::try_from(offset).map_err(|_| malformed("stream offset overflow"))?;
                let length =
                    usize::try_from(len).map_err(|_| malformed("stream length overflow"))?;
                let end = start
                    .checked_add(length)
                    .ok_or_else(|| malformed("stream length overflow"))?;
                let data = slice
                    .get(start..end)
                    .ok_or_else(|| malformed("stream extends beyond the document"))?;
                Ok(StreamData::Owned(data.to_vec()))
            }
        }
    }
}

struct Parser<'a> {
    input: ParserInput<'a>,
    cursor: u64,
    entries: Option<&'a BTreeMap<ObjectRef, XrefEntry>>,
    normalizations: &'a Normalizations,
    origin: SyntaxOrigin,
    object: Option<ObjectRef>,
    max_objects: usize,
}

impl<'a> Parser<'a> {
    fn from_slice(
        bytes: &'a [u8],
        cursor: u64,
        normalizations: &'a Normalizations,
        max_objects: usize,
    ) -> Self {
        Self {
            input: ParserInput::Slice(bytes),
            cursor,
            entries: None,
            normalizations,
            origin: SyntaxOrigin::File,
            object: None,
            max_objects,
        }
    }

    fn from_cursor(
        window: &'a mut WindowCursor,
        cursor: u64,
        normalizations: &'a Normalizations,
        max_objects: usize,
    ) -> Self {
        Self {
            input: ParserInput::Cursor(window),
            cursor,
            entries: None,
            normalizations,
            origin: SyntaxOrigin::File,
            object: None,
            max_objects,
        }
    }

    fn from_cursor_with_entries(
        window: &'a mut WindowCursor,
        cursor: u64,
        entries: &'a BTreeMap<ObjectRef, XrefEntry>,
        normalizations: &'a Normalizations,
        max_objects: usize,
    ) -> Self {
        Self {
            input: ParserInput::Cursor(window),
            cursor,
            entries: Some(entries),
            normalizations,
            origin: SyntaxOrigin::File,
            object: None,
            max_objects,
        }
    }

    fn err_or_io(&mut self, fallback: DocsightError) -> DocsightError {
        self.input.take_io_error().unwrap_or(fallback)
    }

    fn parse_value(&mut self, depth: usize) -> Result<Value, DocsightError> {
        if depth > MAX_DEPTH {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF object nesting".to_owned(),
                limit: MAX_DEPTH as u64,
            });
        }
        self.skip_space_and_comments();
        let next = self.peek_byte();
        match next {
            Some(b'<') if self.peek_next() == Some(b'<') => self.parse_dict_or_stream(depth),
            Some(b'<') => self.parse_hex_string(),
            Some(b'[') => self.parse_array(depth),
            Some(b'(') => self.parse_literal_string(),
            Some(b'/') => self.parse_name().map(Value::Name),
            Some(b't') if self.consume_keyword(b"true") => Ok(Value::Bool(true)),
            Some(b'f') if self.consume_keyword(b"false") => Ok(Value::Bool(false)),
            Some(b'n') if self.consume_keyword(b"null") => Ok(Value::Null),
            Some(b'+') | Some(b'-') | Some(b'.') | Some(b'0'..=b'9') => {
                self.parse_number_or_reference()
            }
            _ => Err(self.err_or_io(malformed("invalid PDF object value"))),
        }
    }

    fn parse_dict_or_stream(&mut self, depth: usize) -> Result<Value, DocsightError> {
        let dictionary_offset = self.cursor;
        self.cursor += 2;
        let mut dict = BTreeMap::new();
        let mut positions = BTreeMap::new();
        loop {
            self.skip_space_and_comments();
            if self.peek_byte() == Some(b'>') && self.peek_next() == Some(b'>') {
                self.cursor += 2;
                break;
            }
            let key_offset = self.cursor;
            let key = self.parse_name()?;
            self.skip_space_and_comments();
            let value_start = self.cursor;
            let value = self.parse_value(depth + 1)?;
            if let Some(previous) = dict.get(&key) {
                let &(first_key_offset, previous_start, previous_end) = positions
                    .get(&key)
                    .ok_or_else(|| malformed("dictionary value has no source range"))?;
                if previous != &value
                    || (contains_real(&value)
                        && !self.input.ranges_equal(
                            previous_start,
                            previous_end,
                            value_start,
                            self.cursor,
                        )?)
                {
                    return Err(DocsightError::MalformedDocumentAt {
                        message: format!(
                            "conflicting or non-identical duplicate PDF dictionary key /{key} at parser-buffer byte {key_offset}"
                        ),
                        location: docsight_core::ErrorLocation {
                            object: self.object.map(|reference| {
                                format!("{} {} R", reference.number, reference.generation)
                            }),
                            offset: Some(key_offset),
                            ..docsight_core::ErrorLocation::default()
                        },
                    });
                }
                let dict_offset_usize = usize::try_from(dictionary_offset)
                    .map_err(|_| malformed("dictionary offset exceeds usize"))?;
                let first_key_usize = usize::try_from(first_key_offset)
                    .map_err(|_| malformed("dictionary offset exceeds usize"))?;
                let key_offset_usize = usize::try_from(key_offset)
                    .map_err(|_| malformed("dictionary offset exceeds usize"))?;
                let normalization = DictionaryNormalization {
                    origin: self.origin,
                    object: self.object,
                    dictionary_offset: dict_offset_usize,
                    first_key_offset: first_key_usize,
                    repeated_key_offset: key_offset_usize,
                    key,
                };
                let mut normalizations = self.normalizations.borrow_mut();
                if !normalizations.contains(&normalization)
                    && normalizations.len() >= MAX_DICTIONARY_NORMALIZATIONS
                {
                    return Err(DocsightError::ResourceLimit {
                        resource: "PDF identical dictionary duplicates".to_owned(),
                        limit: MAX_DICTIONARY_NORMALIZATIONS as u64,
                    });
                }
                normalizations.insert(normalization);
            } else {
                positions.insert(key.clone(), (key_offset, value_start, self.cursor));
                dict.insert(key, value);
            }
        }
        self.skip_space_and_comments();
        if !self.consume_keyword(b"stream") {
            return Ok(Value::Dict(dict));
        }
        self.consume_stream_line_ending()?;
        let length = match dict.get("Length") {
            Some(Value::Int(value)) if *value >= 0 => *value as u64,
            Some(Value::Ref(reference)) => self.parse_indirect_length(*reference)?,
            _ => return Err(malformed("stream has no valid direct length")),
        };
        let end = self
            .cursor
            .checked_add(length)
            .ok_or_else(|| malformed("stream length overflow"))?;
        if end > self.input.len() {
            return Err(malformed("stream extends beyond the document"));
        }
        let data = self.input.make_stream_data(self.cursor, length)?;
        self.cursor = end;
        self.skip_line_ending();
        self.require_keyword(b"endstream")?;
        Ok(Value::Stream(StreamValue {
            dict,
            data,
            decrypt_ref: None,
        }))
    }

    fn parse_indirect_length(&mut self, reference: ObjectRef) -> Result<u64, DocsightError> {
        let entries = self
            .entries
            .ok_or_else(|| malformed("indirect stream length cannot be resolved here"))?;
        let offset = match entries.get(&reference).copied() {
            Some(XrefEntry::Offset(offset)) => offset,
            Some(XrefEntry::Compressed { .. }) => {
                return Err(malformed(
                    "stream length object must not live inside an object stream",
                ));
            }
            None => {
                return Err(malformed(format!(
                    "missing xref entry for stream length object {}",
                    reference.number
                )));
            }
        };
        let saved_cursor = self.cursor;
        let saved_entries = self.entries;
        let saved_origin = self.origin;
        let saved_object = self.object;
        self.cursor = offset;
        self.entries = None;
        self.origin = SyntaxOrigin::File;
        self.object = None;
        let result = (|| -> Result<u64, DocsightError> {
            let number = self.parse_u32()?;
            let generation = self.parse_u16()?;
            if number != reference.number || generation != reference.generation {
                return Err(malformed(
                    "stream length xref entry does not match object header",
                ));
            }
            self.require_keyword(b"obj")?;
            let length = match self.parse_value(0)? {
                Value::Int(value) if value >= 0 => value as u64,
                _ => {
                    return Err(malformed(
                        "indirect stream length must resolve to an integer",
                    ));
                }
            };
            self.require_keyword(b"endobj")?;
            Ok(length)
        })();
        self.cursor = saved_cursor;
        self.entries = saved_entries;
        self.origin = saved_origin;
        self.object = saved_object;
        result
    }

    fn parse_array(&mut self, depth: usize) -> Result<Value, DocsightError> {
        self.cursor += 1;
        let mut values = Vec::new();
        loop {
            self.skip_space_and_comments();
            if self.peek_byte() == Some(b']') {
                self.cursor += 1;
                break;
            }
            if values.len() >= self.max_objects {
                return Err(DocsightError::ResourceLimit {
                    resource: "PDF array items".to_owned(),
                    limit: self.max_objects as u64,
                });
            }
            values.push(self.parse_value(depth + 1)?);
        }
        Ok(Value::Array(values))
    }

    fn parse_number_or_reference(&mut self) -> Result<Value, DocsightError> {
        let first = self.read_number_word()?;
        if let Ok(number) = first.parse::<u32>() {
            let saved = self.cursor;
            if let Ok(generation_word) = self.read_number_word()
                && let Ok(generation) = generation_word.parse::<u16>()
                && self.consume_keyword(b"R")
            {
                return Ok(Value::Ref(ObjectRef { number, generation }));
            }
            self.cursor = saved;
        }
        if first.contains('.') {
            let value = first
                .parse::<f32>()
                .map_err(|_| malformed("invalid real number"))?;
            if !value.is_finite() {
                return Err(malformed("non-finite real number"));
            }
            Ok(Value::Real(value))
        } else {
            first
                .parse::<i64>()
                .map(Value::Int)
                .map_err(|_| malformed("invalid integer"))
        }
    }

    fn parse_name(&mut self) -> Result<String, DocsightError> {
        self.skip_space_and_comments();
        if self.peek_byte() != Some(b'/') {
            return Err(self.err_or_io(malformed("expected PDF name")));
        }
        self.cursor += 1;
        let mut bytes = Vec::new();
        while let Some(byte) = self.peek_byte() {
            if is_delimiter_or_space(byte) {
                break;
            }
            if byte == b'#' {
                self.cursor += 1;
                let high = self
                    .take_byte()
                    .ok_or_else(|| self.err_or_io(malformed("truncated name escape")))?;
                let low = self
                    .take_byte()
                    .ok_or_else(|| self.err_or_io(malformed("truncated name escape")))?;
                bytes.push(hex_pair(high, low)?);
            } else {
                bytes.push(byte);
                self.cursor += 1;
            }
        }
        String::from_utf8(bytes).map_err(|_| malformed("PDF name is not valid UTF-8"))
    }

    fn parse_literal_string(&mut self) -> Result<Value, DocsightError> {
        self.cursor += 1;
        let mut result = Vec::new();
        let mut depth = 1usize;
        while let Some(byte) = self.take_byte() {
            match byte {
                b'(' => {
                    if depth >= MAX_DEPTH {
                        return Err(DocsightError::ResourceLimit {
                            resource: "PDF string nesting".to_owned(),
                            limit: MAX_DEPTH as u64,
                        });
                    }
                    depth += 1;
                    result.push(byte);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(Value::String(result));
                    }
                    result.push(byte);
                }
                b'\\' => self.parse_string_escape(&mut result)?,
                _ => result.push(byte),
            }
        }
        Err(self.err_or_io(malformed("unterminated PDF string")))
    }

    fn parse_string_escape(&mut self, result: &mut Vec<u8>) -> Result<(), DocsightError> {
        let byte = self
            .take_byte()
            .ok_or_else(|| self.err_or_io(malformed("truncated PDF string escape")))?;
        match byte {
            b'n' => result.push(b'\n'),
            b'r' => result.push(b'\r'),
            b't' => result.push(b'\t'),
            b'b' => result.push(8),
            b'f' => result.push(12),
            b'(' | b')' | b'\\' => result.push(byte),
            b'\r' => {
                if self.peek_byte() == Some(b'\n') {
                    self.cursor += 1;
                }
            }
            b'\n' => {}
            b'0'..=b'7' => {
                let mut value = u16::from(byte - b'0');
                for _ in 0..2 {
                    match self.peek_byte() {
                        Some(next @ b'0'..=b'7') => {
                            self.cursor += 1;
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

    fn parse_hex_string(&mut self) -> Result<Value, DocsightError> {
        self.cursor += 1;
        let mut bytes = Vec::new();
        let mut pending: Option<u8> = None;
        loop {
            let byte = self
                .take_byte()
                .ok_or_else(|| self.err_or_io(malformed("unterminated hexadecimal string")))?;
            if byte == b'>' {
                break;
            }
            if !is_space(byte) {
                let nibble = hex_digit(byte)?;
                if let Some(high) = pending.take() {
                    bytes.push((high << 4) | nibble);
                } else {
                    pending = Some(nibble);
                }
            }
        }
        if let Some(high) = pending {
            bytes.push(high << 4);
        }
        Ok(Value::String(bytes))
    }

    fn parse_u32(&mut self) -> Result<u32, DocsightError> {
        self.read_word()?.iter().try_fold(0u32, |value, byte| {
            if !byte.is_ascii_digit() {
                return Err(malformed("expected unsigned integer"));
            }
            value
                .checked_mul(10)
                .and_then(|current| current.checked_add(u32::from(*byte - b'0')))
                .ok_or_else(|| malformed("unsigned integer overflow"))
        })
    }

    fn parse_u16(&mut self) -> Result<u16, DocsightError> {
        let value = self.parse_u32()?;
        u16::try_from(value).map_err(|_| malformed("generation number overflow"))
    }

    fn parse_u64(&mut self) -> Result<u64, DocsightError> {
        self.read_word()?.iter().try_fold(0u64, |value, byte| {
            if !byte.is_ascii_digit() {
                return Err(malformed("expected unsigned integer"));
            }
            value
                .checked_mul(10)
                .and_then(|current| current.checked_add(u64::from(*byte - b'0')))
                .ok_or_else(|| malformed("unsigned integer overflow"))
        })
    }

    fn parse_usize(&mut self) -> Result<usize, DocsightError> {
        let value = self.parse_u64()?;
        usize::try_from(value).map_err(|_| malformed("unsigned integer overflow"))
    }

    fn read_number_word(&mut self) -> Result<String, DocsightError> {
        let word = self.read_word()?;
        String::from_utf8(word).map_err(|_| malformed("number is not ASCII"))
    }

    fn read_word(&mut self) -> Result<Vec<u8>, DocsightError> {
        self.skip_space_and_comments();
        let mut word = Vec::new();
        while let Some(byte) = self.peek_byte() {
            if is_delimiter_or_space(byte) {
                break;
            }
            word.push(byte);
            self.cursor += 1;
        }
        if word.is_empty() {
            return Err(self.err_or_io(malformed("expected PDF token")));
        }
        Ok(word)
    }

    fn require_keyword(&mut self, keyword: &[u8]) -> Result<(), DocsightError> {
        if self.consume_keyword(keyword) {
            Ok(())
        } else {
            Err(self.err_or_io(malformed("missing required PDF keyword")))
        }
    }

    fn consume_keyword(&mut self, keyword: &[u8]) -> bool {
        self.skip_space_and_comments();
        let saved = self.cursor;
        for &expected in keyword {
            match self.peek_byte() {
                Some(byte) if byte == expected => self.cursor += 1,
                _ => {
                    self.cursor = saved;
                    return false;
                }
            }
        }
        if self
            .peek_byte()
            .is_some_and(|byte| !is_delimiter_or_space(byte))
        {
            self.cursor = saved;
            return false;
        }
        true
    }

    fn consume_stream_line_ending(&mut self) -> Result<(), DocsightError> {
        match self.take_byte() {
            Some(b'\r') => {
                if self.peek_byte() == Some(b'\n') {
                    self.cursor += 1;
                }
                Ok(())
            }
            Some(b'\n') => Ok(()),
            _ => Err(self.err_or_io(malformed(
                "stream keyword must be followed by a line ending",
            ))),
        }
    }

    fn skip_line_ending(&mut self) {
        if self.peek_byte() == Some(b'\r') {
            self.cursor += 1;
            if self.peek_byte() == Some(b'\n') {
                self.cursor += 1;
            }
        } else if self.peek_byte() == Some(b'\n') {
            self.cursor += 1;
        }
    }

    fn skip_space_and_comments(&mut self) {
        loop {
            while self.peek_byte().is_some_and(is_space) {
                self.cursor += 1;
            }
            if self.peek_byte() != Some(b'%') {
                break;
            }
            while let Some(byte) = self.take_byte() {
                if byte == b'\r' || byte == b'\n' {
                    break;
                }
            }
        }
    }

    fn peek_byte(&mut self) -> Option<u8> {
        self.input.byte_at(self.cursor)
    }

    fn peek_next(&mut self) -> Option<u8> {
        let next = self.cursor.checked_add(1)?;
        self.input.byte_at(next)
    }

    fn take_byte(&mut self) -> Option<u8> {
        let byte = self.peek_byte()?;
        self.cursor += 1;
        Some(byte)
    }
}

fn is_space(byte: u8) -> bool {
    matches!(byte, 0 | 9 | 10 | 12 | 13 | 32)
}

fn is_delimiter_or_space(byte: u8) -> bool {
    is_space(byte)
        || matches!(
            byte,
            b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
        )
}

fn hex_pair(high: u8, low: u8) -> Result<u8, DocsightError> {
    Ok(hex_digit(high)? * 16 + hex_digit(low)?)
}

fn hex_digit(byte: u8) -> Result<u8, DocsightError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(malformed("invalid hexadecimal digit")),
    }
}

pub(crate) fn malformed(message: impl Into<String>) -> DocsightError {
    DocsightError::MalformedDocument {
        message: message.into(),
    }
}

fn xref_limit_with(limit: usize) -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "PDF xref entries".to_owned(),
        limit: limit as u64,
    }
}

fn contains_real(value: &Value) -> bool {
    match value {
        Value::Real(_) => true,
        Value::Array(values) => values.iter().any(contains_real),
        Value::Dict(values) => values.values().any(contains_real),
        Value::Stream(stream) => stream.dict.values().any(contains_real),
        _ => false,
    }
}

#[cfg(test)]
mod dictionary_normalization_tests {
    use super::*;

    fn parse(bytes: &[u8], normalizations: &Normalizations) -> Result<Value, DocsightError> {
        Parser::from_slice(bytes, 0, normalizations, MAX_OBJECTS).parse_value(0)
    }

    #[test]
    fn identical_values_are_normalized_with_exact_source_positions() -> Result<(), DocsightError> {
        let bytes = b"<< /ViewerPreferences << /DisplayDocTitle true >> /ViewerPreferences<</DisplayDocTitle true>> >>";
        let normalizations = Normalizations::default();
        let value = parse(bytes, &normalizations)?;
        let Value::Dict(dict) = &value else {
            return Err(malformed("expected dictionary"));
        };
        assert_eq!(dict.len(), 1);
        let records = normalizations.borrow();
        assert_eq!(records.len(), 1);
        let record = records
            .first()
            .ok_or_else(|| malformed("normalization missing"))?;
        assert_eq!(record.key, "ViewerPreferences");
        assert_eq!(record.dictionary_offset, 0);
        assert_eq!(record.first_key_offset, 3);
        assert_eq!(
            &bytes[record.repeated_key_offset..record.repeated_key_offset + 18],
            b"/ViewerPreferences"
        );
        drop(records);
        assert_eq!(parse(bytes, &normalizations)?, value);
        assert_eq!(normalizations.borrow().len(), 1);
        Ok(())
    }

    #[test]
    fn equal_parsed_values_do_not_require_identical_whitespace_or_dictionary_order()
    -> Result<(), DocsightError> {
        for bytes in [
            b"<< /Item [true null /Name 7 2 0 R] /Item [ true % ignored\n null /N#61me 7 2 0 R ] >>".as_slice(),
            b"<< /Item << /A true /B 3 >> /Item << /B 3 /A true >> >>".as_slice(),
            b"<< /Item (same) /Item <73616d65> >>".as_slice(),
            b"<< /Item 1.25 /Item 1.25 >>".as_slice(),
        ] {
            let records = Normalizations::default();
            parse(bytes, &records)?;
            assert_eq!(records.borrow().len(), 1);
        }
        Ok(())
    }

    #[test]
    fn conflicts_and_rounded_real_collisions_are_not_normalized() {
        for bytes in [
            b"<< /Item true /Item false >>".as_slice(),
            b"<< /Item 1 /Item 1.0 >>".as_slice(),
            b"<< /Item 2 0 R /Item 3 0 R >>".as_slice(),
            b"<< /Item [1 2] /Item [1 3] >>".as_slice(),
            b"<< /Item << /A true >> /Item << /A false >> >>".as_slice(),
            b"<< /Item 16777216.0 /Item 16777217.0 >>".as_slice(),
        ] {
            assert!(matches!(
                parse(bytes, &Normalizations::default()),
                Err(DocsightError::MalformedDocumentAt { .. })
            ));
        }
    }

    #[test]
    fn normalization_budget_is_bounded_including_repeat_occurrences() -> Result<(), DocsightError> {
        for count in [
            MAX_DICTIONARY_NORMALIZATIONS - 1,
            MAX_DICTIONARY_NORMALIZATIONS,
            MAX_DICTIONARY_NORMALIZATIONS + 1,
        ] {
            let bytes = format!("<< /Flag true {} >>", "/Flag true ".repeat(count));
            let records = Normalizations::default();
            let result = parse(bytes.as_bytes(), &records);
            if count <= MAX_DICTIONARY_NORMALIZATIONS {
                result?;
                assert_eq!(records.borrow().len(), count);
            } else {
                assert!(
                    matches!(result, Err(DocsightError::ResourceLimit { resource, limit }) if resource == "PDF identical dictionary duplicates" && limit == MAX_DICTIONARY_NORMALIZATIONS as u64)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn decoded_object_stream_locations_are_not_file_offsets() -> Result<(), DocsightError> {
        let records = Normalizations::default();
        let reference = ObjectRef {
            number: 9,
            generation: 0,
        };
        parse_object_stream_value(b"<< /Flag true /Flag true >>", 0, 5, reference, &records)?;
        let records = records.borrow();
        let record = records
            .first()
            .ok_or_else(|| malformed("normalization missing"))?;
        assert_eq!(record.origin, SyntaxOrigin::ObjectStream(5));
        assert_eq!(record.object, Some(reference));
        Ok(())
    }

    #[test]
    fn unencrypted_pdf_stream_uses_zero_copy_source_range() -> Result<(), DocsightError> {
        let payload = b"BT (Hello) Tj ET";
        let bytes = format!(
            "<< /Length {} >>\nstream\n{}\nendstream",
            payload.len(),
            std::str::from_utf8(payload).map_err(|_| malformed("utf8"))?
        );
        let source: Arc<dyn ByteSource> =
            Arc::new(docsight_core::MemByteSource::from(bytes.into_bytes()));
        let records = Normalizations::default();
        let mut cursor = WindowCursor::new(Arc::clone(&source));
        let value = Parser::from_cursor(&mut cursor, 0, &records, MAX_OBJECTS).parse_value(0)?;
        let Value::Stream(stream) = value else {
            return Err(malformed("expected stream"));
        };
        assert!(stream.data.is_source());
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut stream.data.open_reader(&source)?, &mut out)
            .map_err(|error| malformed(error.to_string()))?;
        assert_eq!(out, payload);
        Ok(())
    }

    #[test]
    fn parse_xref_accepts_more_than_sixty_four_incremental_sections() -> Result<(), DocsightError> {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let catalog_offset = pdf.len();
        pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let pages_offset = pdf.len();
        pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Count 0 /Kids [] >>\nendobj\n");
        let mut prev_xref = pdf.len();
        pdf.extend_from_slice(
            format!(
                "xref\n0 3\n0000000000 65535 f \n{catalog_offset:010} 00000 n \n{pages_offset:010} 00000 n \ntrailer\n<< /Size 3 /Root 1 0 R >>\n"
            )
            .as_bytes(),
        );
        for _ in 0..69_usize {
            let xref_offset = pdf.len();
            pdf.extend_from_slice(
                format!(
                    "xref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size 3 /Root 1 0 R /Prev {prev_xref} >>\n"
                )
                .as_bytes(),
            );
            prev_xref = xref_offset;
        }
        pdf.extend_from_slice(format!("startxref\n{prev_xref}\n%%EOF\n").as_bytes());
        let source: Arc<dyn ByteSource> = Arc::new(docsight_core::MemByteSource::from(pdf));
        let xref = parse_xref_from_source(source, MAX_OBJECTS)?;
        assert!(xref.entries.contains_key(&ObjectRef {
            number: 1,
            generation: 0
        }));
        assert!(xref.entries.contains_key(&ObjectRef {
            number: 2,
            generation: 0
        }));
        Ok(())
    }

    #[test]
    fn parse_hex_string_packs_even_and_odd_nibbles_with_whitespace() -> Result<(), DocsightError> {
        let records = Normalizations::default();
        let source: Arc<dyn ByteSource> = Arc::new(docsight_core::MemByteSource::from(
            b"<48 65 6c6c6f>".to_vec(),
        ));
        let mut even_cursor = WindowCursor::new(source);
        let even =
            Parser::from_cursor(&mut even_cursor, 0, &records, MAX_OBJECTS).parse_value(0)?;
        assert_eq!(even, Value::String(b"Hello".to_vec()));

        let odd_source: Arc<dyn ByteSource> =
            Arc::new(docsight_core::MemByteSource::from(b"<4 8 6>".to_vec()));
        let mut odd_cursor = WindowCursor::new(odd_source);
        let odd = Parser::from_cursor(&mut odd_cursor, 0, &records, MAX_OBJECTS).parse_value(0)?;
        assert_eq!(odd, Value::String(vec![0x48, 0x60]));
        Ok(())
    }

    #[test]
    fn pooled_window_cursor_reuses_window_across_indirect_objects_and_lengths()
    -> Result<(), DocsightError> {
        let payload = b"BT (Pooled) Tj ET";
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let stream_offset = pdf.len() as u64;
        pdf.extend_from_slice(b"1 0 obj\n<< /Length 2 0 R >>\nstream\n");
        pdf.extend_from_slice(payload);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        let len_offset = pdf.len() as u64;
        pdf.extend_from_slice(format!("2 0 obj\n{}\nendobj\n", payload.len()).as_bytes());
        let dict_offset = pdf.len() as u64;
        pdf.extend_from_slice(b"3 0 obj\n<< /Answer 42 >>\nendobj\n");
        let mut entries = BTreeMap::new();
        entries.insert(
            ObjectRef {
                number: 1,
                generation: 0,
            },
            XrefEntry::Offset(stream_offset),
        );
        entries.insert(
            ObjectRef {
                number: 2,
                generation: 0,
            },
            XrefEntry::Offset(len_offset),
        );
        entries.insert(
            ObjectRef {
                number: 3,
                generation: 0,
            },
            XrefEntry::Offset(dict_offset),
        );
        let source: Arc<dyn ByteSource> = Arc::new(docsight_core::MemByteSource::from(pdf));
        let normalizations = Normalizations::default();
        let mut cursor = WindowCursor::new(Arc::clone(&source));
        let first = parse_object_from_cursor_with_limit(
            &mut cursor,
            stream_offset,
            ObjectRef {
                number: 1,
                generation: 0,
            },
            &entries,
            &normalizations,
            MAX_OBJECTS,
        )?;
        let Value::Stream(stream) = first else {
            return Err(malformed("expected indirect-length stream"));
        };
        let mut decoded = Vec::new();
        std::io::Read::read_to_end(&mut stream.data.open_reader(&source)?, &mut decoded)
            .map_err(|error| malformed(error.to_string()))?;
        assert_eq!(decoded, payload);
        let second = parse_object_from_cursor_with_limit(
            &mut cursor,
            dict_offset,
            ObjectRef {
                number: 3,
                generation: 0,
            },
            &entries,
            &normalizations,
            MAX_OBJECTS,
        )?;
        assert!(matches!(second, Value::Dict(dict) if dict.get("Answer") == Some(&Value::Int(42))));
        assert_eq!(cursor.refills(), 1);
        Ok(())
    }
}
