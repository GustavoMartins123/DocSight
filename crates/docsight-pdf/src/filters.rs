use crate::syntax::{StreamValue, Value, malformed};
use docsight_core::{ByteSource, DocsightError};
use std::collections::BTreeMap;
#[cfg(test)]
use std::io::Cursor;
use std::io::{self, Read};
use std::sync::Arc;

#[cfg(test)]
const MAX_FLATE_OUTPUT_BYTES: u64 = docsight_core::MAX_INSPECT_BYTES;
const MAX_PREDICTOR_COLUMNS: usize = 1 << 20;
const STREAM_SCRATCH_BYTES: usize = 16 * 1024;
const LZW_CLEAR_CODE: u16 = 256;
const LZW_EOD_CODE: u16 = 257;
const LZW_TABLE_SIZE: usize = 4096;
const LZW_NO_PREFIX: u16 = u16::MAX;

#[derive(Debug)]
struct FilterErrorWrapper(DocsightError);

impl std::fmt::Display for FilterErrorWrapper {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl std::error::Error for FilterErrorWrapper {}

fn filter_io_error(error: DocsightError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, FilterErrorWrapper(error))
}

pub(crate) fn unwrap_stream_io_error(error: io::Error, context: &str) -> DocsightError {
    let message = error.to_string();
    if let Some(inner) = error.into_inner() {
        match inner.downcast::<FilterErrorWrapper>() {
            Ok(wrapped) => return wrapped.0,
            Err(_) => {
                return DocsightError::MalformedDocument {
                    message: format!("{context}: {message}"),
                };
            }
        }
    }
    DocsightError::MalformedDocument {
        message: format!("{context}: {message}"),
    }
}

pub(crate) fn stream_crypt_filter_name(
    dict: &BTreeMap<String, Value>,
) -> Result<Option<String>, DocsightError> {
    let filter = match dict.get("Filter") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Ref(_)) => {
            return Err(DocsightError::UnsupportedFeature {
                feature: "PDF stream Filter or DecodeParms given indirectly".to_owned(),
            });
        }
        Some(value) => value,
    };
    let names = match filter {
        Value::Name(name) => vec![name.as_str()],
        Value::Array(values) => values
            .iter()
            .map(|value| match value {
                Value::Name(name) => Ok(name.as_str()),
                Value::Ref(_) => Err(DocsightError::UnsupportedFeature {
                    feature: "PDF stream Filter or DecodeParms given indirectly".to_owned(),
                }),
                _ => Err(malformed("stream Filter array must contain names")),
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(malformed("stream Filter must be a name or an array")),
    };
    if names.iter().skip(1).any(|name| *name == "Crypt") {
        return Err(malformed(
            "Crypt filter must be the first filter in a stream",
        ));
    }
    if names.first().copied() != Some("Crypt") {
        return Ok(None);
    }
    let first_parm = match dict.get("DecodeParms") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Ref(_)) => {
            return Err(DocsightError::UnsupportedFeature {
                feature: "PDF stream Filter or DecodeParms given indirectly".to_owned(),
            });
        }
        Some(Value::Dict(dict)) if names.len() == 1 => Value::Dict(dict.clone()),
        Some(Value::Dict(_)) => {
            return Err(malformed(
                "DecodeParms must be an array when Filter is an array",
            ));
        }
        Some(Value::Array(values)) if values.len() == names.len() => {
            values.first().cloned().unwrap_or(Value::Null)
        }
        Some(Value::Array(_)) => {
            return Err(malformed("DecodeParms length must match Filter length"));
        }
        Some(_) => return Err(malformed("DecodeParms must be a dictionary or an array")),
    };
    crypt_decode_parms_name(&first_parm).map(Some)
}

fn crypt_decode_parms_name(parm: &Value) -> Result<String, DocsightError> {
    match parm {
        Value::Null => Ok("Identity".to_owned()),
        Value::Ref(_) => Err(DocsightError::UnsupportedFeature {
            feature: "PDF stream Filter or DecodeParms given indirectly".to_owned(),
        }),
        Value::Dict(dict) => {
            match dict.get("Type") {
                None | Some(Value::Null) => {}
                Some(Value::Name(name)) if name == "CryptFilterDecodeParms" => {}
                Some(Value::Ref(_)) => {
                    return Err(DocsightError::UnsupportedFeature {
                        feature: "PDF stream Filter or DecodeParms given indirectly".to_owned(),
                    });
                }
                Some(_) => {
                    return Err(malformed(
                        "Crypt DecodeParms Type must be CryptFilterDecodeParms",
                    ));
                }
            }
            match dict.get("Name") {
                None | Some(Value::Null) => Ok("Identity".to_owned()),
                Some(Value::Name(name)) => Ok(name.clone()),
                Some(Value::Ref(_)) => Err(DocsightError::UnsupportedFeature {
                    feature: "PDF stream Filter or DecodeParms given indirectly".to_owned(),
                }),
                Some(_) => Err(malformed("Crypt DecodeParms Name must be a name")),
            }
        }
        _ => Err(malformed("DecodeParms must be a dictionary")),
    }
}

pub(crate) fn open_decoded_stream_reader<'a>(
    dict: &BTreeMap<String, Value>,
    raw_reader: Box<dyn Read + 'a>,
    skip_final_filter: bool,
    max_output_bytes: Option<u64>,
) -> Result<Box<dyn Read + 'a>, DocsightError> {
    let mut filter_value = dict.get("Filter").cloned();
    let mut parms_value = dict.get("DecodeParms").cloned();
    if skip_final_filter {
        match filter_value.take() {
            None | Some(Value::Null) => {
                filter_value = None;
            }
            Some(Value::Name(_)) => {
                filter_value = None;
                parms_value = None;
            }
            Some(Value::Array(mut values)) if !values.is_empty() => {
                let original_len = values.len();
                values.pop();
                filter_value = if values.is_empty() {
                    None
                } else {
                    Some(Value::Array(values))
                };
                parms_value = match parms_value.take() {
                    Some(Value::Array(mut parms)) if parms.len() == original_len => {
                        parms.pop();
                        Some(Value::Array(parms))
                    }
                    _ => None,
                };
            }
            Some(Value::Ref(_)) => {
                return Err(DocsightError::UnsupportedFeature {
                    feature: "PDF stream Filter given indirectly".to_owned(),
                });
            }
            _ => {
                return Err(malformed("stream Filter must be a name or an array"));
            }
        }
    }
    let filter = match filter_value {
        None | Some(Value::Null) => {
            return Ok(match max_output_bytes {
                Some(limit) => Box::new(BoundedReader::new(raw_reader, limit)),
                None => raw_reader,
            });
        }
        Some(Value::Ref(_)) => {
            return Err(DocsightError::UnsupportedFeature {
                feature: "PDF stream Filter or DecodeParms given indirectly".to_owned(),
            });
        }
        Some(value) => value,
    };
    let parms = match parms_value {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Ref(_)) => {
            return Err(DocsightError::UnsupportedFeature {
                feature: "PDF stream Filter or DecodeParms given indirectly".to_owned(),
            });
        }
        Some(value) => value,
    };
    let names = match &filter {
        Value::Name(name) => vec![name.clone()],
        Value::Array(values) => values
            .iter()
            .map(|value| match value {
                Value::Name(name) => Ok(name.clone()),
                _ => Err(malformed("stream Filter array must contain names")),
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(malformed("stream Filter must be a name or an array")),
    };
    let parm_list = match parms {
        Value::Null => vec![Value::Null; names.len()],
        Value::Dict(dict) => {
            let mut list = vec![Value::Null; names.len()];
            if let Some(first) = list.first_mut() {
                *first = Value::Dict(dict);
            }
            list
        }
        Value::Array(values) if values.len() == names.len() => values,
        Value::Array(_) => return Err(malformed("DecodeParms length must match Filter length")),
        _ => return Err(malformed("DecodeParms must be a dictionary or an array")),
    };
    let mut reader: Box<dyn Read + 'a> = raw_reader;
    for (index, (name, parm)) in names.iter().zip(parm_list).enumerate() {
        if matches!(parm, Value::Ref(_)) {
            return Err(DocsightError::UnsupportedFeature {
                feature: "PDF stream Filter or DecodeParms given indirectly".to_owned(),
            });
        }
        if name == "Crypt" {
            if index != 0 {
                return Err(malformed(
                    "Crypt filter must be the first filter in a stream",
                ));
            }
            let _ = crypt_decode_parms_name(&parm)?;
            if let Some(limit) = max_output_bytes {
                reader = Box::new(BoundedReader::new(reader, limit));
            }
            continue;
        }
        reader = match name.as_str() {
            "FlateDecode" | "Fl" => Box::new(FlateReader {
                inner: flate2::read::ZlibDecoder::new(reader),
            }),
            "ASCII85Decode" | "A85" => Box::new(Ascii85Reader::new(reader)),
            "ASCIIHexDecode" | "AHx" => Box::new(AsciiHexReader::new(reader)),
            "LZWDecode" | "LZW" => {
                let early_change = match &parm {
                    Value::Dict(dict) => match dict.get("EarlyChange") {
                        Some(Value::Ref(_)) => {
                            return Err(DocsightError::UnsupportedFeature {
                                feature: "PDF stream Filter or DecodeParms given indirectly"
                                    .to_owned(),
                            });
                        }
                        Some(Value::Int(value)) => *value != 0,
                        Some(Value::Null) | None => true,
                        _ => return Err(malformed("EarlyChange must be an integer")),
                    },
                    Value::Null => true,
                    _ => return Err(malformed("DecodeParms must be a dictionary")),
                };
                Box::new(LzwReader::new(reader, early_change))
            }
            "RunLengthDecode" | "RL" => Box::new(RunLengthReader::new(reader)),
            other => {
                return Err(DocsightError::UnsupportedFeature {
                    feature: format!("PDF stream filter {other}"),
                });
            }
        };
        if let Some(limit) = max_output_bytes {
            reader = Box::new(BoundedReader::new(reader, limit));
        }
        reader = wrap_predictor(&parm, reader)?;
        if let Some(limit) = max_output_bytes {
            reader = Box::new(BoundedReader::new(reader, limit));
        }
    }
    Ok(reader)
}

pub(crate) fn decode_stream_from_source(
    stream: &StreamValue,
    source: &Arc<dyn ByteSource>,
) -> Result<Vec<u8>, DocsightError> {
    let raw_reader = Box::new(stream.data.open_reader(source)?);
    let mut reader = open_decoded_stream_reader(&stream.dict, raw_reader, false, None)?;
    read_stream_to_vec(&mut reader)
}

pub(crate) fn read_stream_to_vec(reader: &mut dyn Read) -> Result<Vec<u8>, DocsightError> {
    let mut output = Vec::new();
    let mut chunk = [0_u8; STREAM_SCRATCH_BYTES];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(output),
            Ok(read) => {
                let needed = output.len().saturating_add(read) as u64;
                output
                    .try_reserve(read)
                    .map_err(|_| DocsightError::ResourceLimit {
                        resource: "decoded PDF content bytes".to_owned(),
                        limit: needed,
                    })?;
                output.extend_from_slice(&chunk[..read]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(unwrap_stream_io_error(error, "PDF stream decode failed")),
        }
    }
}

struct FlateReader<R: Read> {
    inner: flate2::read::ZlibDecoder<R>,
}

impl<R: Read> Read for FlateReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf).map_err(|error| {
            if error
                .get_ref()
                .is_some_and(|inner| inner.is::<FilterErrorWrapper>())
            {
                error
            } else {
                filter_io_error(DocsightError::MalformedDocument {
                    message: format!("FlateDecode stream is invalid: {error}"),
                })
            }
        })
    }
}

struct BoundedReader<R: Read> {
    inner: R,
    limit: u64,
    emitted: u64,
}

impl<R: Read> BoundedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            limit,
            emitted: 0,
        }
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let read = self.inner.read(buf)?;
        if read == 0 {
            return Ok(0);
        }
        let next = self
            .emitted
            .checked_add(read as u64)
            .ok_or_else(|| filter_io_error(output_limit(self.limit)))?;
        if next > self.limit {
            return Err(filter_io_error(output_limit(self.limit)));
        }
        self.emitted = next;
        Ok(read)
    }
}

struct ByteBufReader<R: Read> {
    inner: R,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
}

impl<R: Read> ByteBufReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            buf: vec![0_u8; STREAM_SCRATCH_BYTES],
            pos: 0,
            filled: 0,
        }
    }

    fn next_byte(&mut self) -> io::Result<Option<u8>> {
        if self.pos >= self.filled {
            loop {
                match self.inner.read(&mut self.buf) {
                    Ok(0) => return Ok(None),
                    Ok(read) => {
                        self.pos = 0;
                        self.filled = read;
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
        }
        let byte = self.buf[self.pos];
        self.pos += 1;
        Ok(Some(byte))
    }

    fn read_exact_or_eof(&mut self, dst: &mut [u8]) -> io::Result<bool> {
        let mut written = 0_usize;
        while written < dst.len() {
            if self.pos < self.filled {
                let take = (self.filled - self.pos).min(dst.len() - written);
                dst[written..written + take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
                self.pos += take;
                written += take;
                continue;
            }
            loop {
                match self.inner.read(&mut self.buf) {
                    Ok(0) if written == 0 => return Ok(false),
                    Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
                    Ok(read) => {
                        self.pos = 0;
                        self.filled = read;
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(true)
    }
}

struct AsciiHexReader<R: Read> {
    inner: ByteBufReader<R>,
    high: Option<u8>,
    finished: bool,
}

impl<R: Read> AsciiHexReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner: ByteBufReader::new(inner),
            high: None,
            finished: false,
        }
    }
}

impl<R: Read> Read for AsciiHexReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.finished {
            return Ok(0);
        }
        let mut written = 0_usize;
        while written < buf.len() {
            let Some(byte) = self.inner.next_byte()? else {
                self.finished = true;
                if let Some(first) = self.high.take() {
                    buf[written] = first << 4;
                    written += 1;
                }
                break;
            };
            if byte.is_ascii_whitespace() {
                continue;
            }
            if byte == b'>' {
                self.finished = true;
                if let Some(first) = self.high.take() {
                    buf[written] = first << 4;
                    written += 1;
                }
                break;
            }
            let nibble = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                b'A'..=b'F' => byte - b'A' + 10,
                _ => {
                    return Err(filter_io_error(malformed(
                        "ASCIIHexDecode stream has a non-hex byte",
                    )));
                }
            };
            match self.high.take() {
                None => self.high = Some(nibble),
                Some(first) => {
                    buf[written] = (first << 4) | nibble;
                    written += 1;
                }
            }
        }
        Ok(written)
    }
}

struct Ascii85Reader<R: Read> {
    inner: ByteBufReader<R>,
    started: bool,
    pending_first: Option<u8>,
    group: [u8; 5],
    filled: usize,
    out: [u8; 4],
    out_pos: usize,
    out_len: usize,
    finished: bool,
}

impl<R: Read> Ascii85Reader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner: ByteBufReader::new(inner),
            started: false,
            pending_first: None,
            group: [0_u8; 5],
            filled: 0,
            out: [0_u8; 4],
            out_pos: 0,
            out_len: 0,
            finished: false,
        }
    }

    fn next_source_byte(&mut self) -> io::Result<Option<u8>> {
        if let Some(byte) = self.pending_first.take() {
            return Ok(Some(byte));
        }
        if !self.started {
            self.started = true;
            let Some(first) = self.inner.next_byte()? else {
                return Ok(None);
            };
            if first == b'<' {
                let second = self.inner.next_byte()?;
                if second == Some(b'~') {
                    return self.inner.next_byte();
                }
                self.pending_first = second;
                return Ok(Some(first));
            }
            return Ok(Some(first));
        }
        self.inner.next_byte()
    }

    fn fill_out(&mut self) -> io::Result<()> {
        while self.out_pos >= self.out_len && !self.finished {
            let Some(byte) = self.next_source_byte()? else {
                return Err(filter_io_error(malformed(
                    "ASCII85Decode stream is missing its ~> terminator",
                )));
            };
            if byte.is_ascii_whitespace() {
                continue;
            }
            if byte == b'~' {
                if self.next_source_byte()? != Some(b'>') {
                    return Err(filter_io_error(malformed(
                        "ASCII85Decode stream has an invalid end-of-data marker",
                    )));
                }
                self.finished = true;
                if self.filled == 1 {
                    return Err(filter_io_error(malformed(
                        "ASCII85Decode stream ends with a single symbol",
                    )));
                }
                if self.filled > 1 {
                    let mut padded = self.group;
                    for slot in padded.iter_mut().skip(self.filled) {
                        *slot = 84;
                    }
                    let decoded = ascii85_group(&padded, 5).map_err(filter_io_error)?;
                    self.out = decoded;
                    self.out_pos = 0;
                    self.out_len = self.filled - 1;
                    self.filled = 0;
                }
                return Ok(());
            }
            if byte == b'z' && self.filled == 0 {
                self.out = [0, 0, 0, 0];
                self.out_pos = 0;
                self.out_len = 4;
                return Ok(());
            }
            if !(b'!'..=b'u').contains(&byte) {
                return Err(filter_io_error(malformed(
                    "ASCII85Decode stream has an invalid byte",
                )));
            }
            self.group[self.filled] = byte - b'!';
            self.filled += 1;
            if self.filled == 5 {
                let decoded = ascii85_group(&self.group, 5).map_err(filter_io_error)?;
                self.out = decoded;
                self.out_pos = 0;
                self.out_len = 4;
                self.filled = 0;
                return Ok(());
            }
        }
        Ok(())
    }
}

impl<R: Read> Read for Ascii85Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.fill_out()?;
        let available = &self.out[self.out_pos..self.out_len];
        let count = available.len().min(buf.len());
        buf[..count].copy_from_slice(&available[..count]);
        self.out_pos += count;
        Ok(count)
    }
}

struct RunLengthReader<R: Read> {
    inner: ByteBufReader<R>,
    literal_remaining: usize,
    repeat_remaining: usize,
    repeat_byte: u8,
    finished: bool,
}

impl<R: Read> RunLengthReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner: ByteBufReader::new(inner),
            literal_remaining: 0,
            repeat_remaining: 0,
            repeat_byte: 0,
            finished: false,
        }
    }
}

impl<R: Read> Read for RunLengthReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.finished {
            return Ok(0);
        }
        let mut written = 0_usize;
        while written < buf.len() {
            if self.literal_remaining > 0 {
                let Some(byte) = self.inner.next_byte()? else {
                    return Err(filter_io_error(malformed(
                        "RunLengthDecode stream is truncated",
                    )));
                };
                buf[written] = byte;
                written += 1;
                self.literal_remaining -= 1;
                continue;
            }
            if self.repeat_remaining > 0 {
                let take = self.repeat_remaining.min(buf.len() - written);
                buf[written..written + take].fill(self.repeat_byte);
                written += take;
                self.repeat_remaining -= take;
                continue;
            }
            let Some(length) = self.inner.next_byte()? else {
                self.finished = true;
                break;
            };
            match length {
                128 => {
                    self.finished = true;
                    break;
                }
                0..=127 => {
                    self.literal_remaining = usize::from(length) + 1;
                }
                _ => {
                    let Some(byte) = self.inner.next_byte()? else {
                        return Err(filter_io_error(malformed(
                            "RunLengthDecode stream is truncated",
                        )));
                    };
                    self.repeat_byte = byte;
                    self.repeat_remaining = 257 - usize::from(length);
                }
            }
        }
        Ok(written)
    }
}

struct LzwReader<R: Read> {
    inner: ByteBufReader<R>,
    bit_buf: u64,
    bit_count: u8,
    width: u8,
    early_change: bool,
    prefix: [u16; LZW_TABLE_SIZE],
    suffix: [u8; LZW_TABLE_SIZE],
    stack: [u8; LZW_TABLE_SIZE],
    stack_len: usize,
    table_len: usize,
    prev_code: Option<u16>,
    prev_first: u8,
    finished: bool,
}

impl<R: Read> LzwReader<R> {
    fn new(inner: R, early_change: bool) -> Self {
        let mut suffix = [0_u8; LZW_TABLE_SIZE];
        for (value, slot) in suffix.iter_mut().enumerate().take(256) {
            *slot = value as u8;
        }
        Self {
            inner: ByteBufReader::new(inner),
            bit_buf: 0,
            bit_count: 0,
            width: 9,
            early_change,
            prefix: [LZW_NO_PREFIX; LZW_TABLE_SIZE],
            suffix,
            stack: [0_u8; LZW_TABLE_SIZE],
            stack_len: 0,
            table_len: 258,
            prev_code: None,
            prev_first: 0,
            finished: false,
        }
    }

    fn refill_bits(&mut self) -> io::Result<()> {
        while self.bit_count <= 56 {
            let Some(byte) = self.inner.next_byte()? else {
                break;
            };
            self.bit_buf = (self.bit_buf << 8) | u64::from(byte);
            self.bit_count += 8;
        }
        Ok(())
    }

    fn next_code(&mut self) -> io::Result<Option<u16>> {
        self.refill_bits()?;
        if self.bit_count < self.width {
            if self.bit_count < 8 {
                return Ok(None);
            }
            return Err(filter_io_error(malformed(
                "LZWDecode stream ends inside a code",
            )));
        }
        let shift = self.bit_count - self.width;
        let mask = (1_u64 << self.width) - 1;
        let code = ((self.bit_buf >> shift) & mask) as u16;
        self.bit_count = shift;
        self.bit_buf &= (1_u64 << shift) - 1;
        Ok(Some(code))
    }

    fn observe_table(&mut self) {
        let offset = usize::from(self.early_change);
        while self.width < 12 && self.table_len >= (1_usize << self.width).saturating_sub(offset) {
            self.width += 1;
        }
    }

    fn decode_next_sequence(&mut self) -> io::Result<bool> {
        while !self.finished {
            let Some(code) = self.next_code()? else {
                self.finished = true;
                return Ok(false);
            };
            match code {
                LZW_CLEAR_CODE => {
                    self.table_len = 258;
                    self.prev_code = None;
                    self.width = 9;
                }
                LZW_EOD_CODE => {
                    self.finished = true;
                    return Ok(false);
                }
                _ => {
                    let mut stack_len = 0_usize;
                    let mut cursor = if (code as usize) < self.table_len {
                        code
                    } else if code as usize == self.table_len {
                        let Some(prev) = self.prev_code else {
                            return Err(filter_io_error(malformed(
                                "LZWDecode stream references an undefined code",
                            )));
                        };
                        self.stack[0] = self.prev_first;
                        stack_len = 1;
                        prev
                    } else {
                        return Err(filter_io_error(malformed(
                            "LZWDecode stream references an undefined code",
                        )));
                    };
                    while cursor != LZW_NO_PREFIX {
                        let index = usize::from(cursor);
                        if index >= self.table_len || stack_len >= LZW_TABLE_SIZE {
                            return Err(filter_io_error(malformed(
                                "LZWDecode stream references an undefined code",
                            )));
                        }
                        self.stack[stack_len] = self.suffix[index];
                        stack_len += 1;
                        cursor = self.prefix[index];
                    }
                    if stack_len == 0 {
                        return Err(filter_io_error(malformed(
                            "LZWDecode stream references an undefined code",
                        )));
                    }
                    let first_byte = self.stack[stack_len - 1];
                    if let Some(prev) = self.prev_code
                        && self.table_len < LZW_TABLE_SIZE
                    {
                        self.prefix[self.table_len] = prev;
                        self.suffix[self.table_len] = first_byte;
                        self.table_len += 1;
                    }
                    self.prev_code = Some(code);
                    self.prev_first = first_byte;
                    self.stack_len = stack_len;
                    self.observe_table();
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

impl<R: Read> Read for LzwReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut written = 0_usize;
        while written < buf.len() {
            if self.stack_len == 0 && !self.decode_next_sequence()? {
                break;
            }
            let take = self.stack_len.min(buf.len() - written);
            for slot in &mut buf[written..written + take] {
                self.stack_len -= 1;
                *slot = self.stack[self.stack_len];
            }
            written += take;
        }
        Ok(written)
    }
}

fn integer(parms: &BTreeMap<String, Value>, key: &str, default: i64) -> Result<i64, DocsightError> {
    let Some(value) = parms.get(key) else {
        return Ok(default);
    };
    match value {
        Value::Ref(_) => Err(DocsightError::UnsupportedFeature {
            feature: "PDF stream Filter or DecodeParms given indirectly".to_owned(),
        }),
        Value::Int(number) => Ok(*number),
        Value::Null => Ok(default),
        _ => Err(malformed(format!("DecodeParms {key} must be an integer"))),
    }
}

fn wrap_predictor<'a>(
    parms: &Value,
    reader: Box<dyn Read + 'a>,
) -> Result<Box<dyn Read + 'a>, DocsightError> {
    let Value::Dict(parms) = parms else {
        return Ok(reader);
    };
    let predictor = integer(parms, "Predictor", 1)?;
    if predictor <= 1 {
        return Ok(reader);
    }
    let colors = integer(parms, "Colors", 1)?;
    let bits = integer(parms, "BitsPerComponent", 8)?;
    let columns = integer(parms, "Columns", 1)?;
    if !(1..=32).contains(&colors)
        || !matches!(bits, 1 | 2 | 4 | 8 | 16)
        || !(1..=MAX_PREDICTOR_COLUMNS as i64).contains(&columns)
    {
        return Err(malformed("DecodeParms predictor geometry is out of range"));
    }
    let colors =
        usize::try_from(colors).map_err(|_| malformed("DecodeParms Colors is out of range"))?;
    let bits = usize::try_from(bits)
        .map_err(|_| malformed("DecodeParms BitsPerComponent is out of range"))?;
    let columns =
        usize::try_from(columns).map_err(|_| malformed("DecodeParms Columns is out of range"))?;
    let (bytes_per_pixel, row_length) = predictor_geometry(colors, bits, columns)?;
    match predictor {
        2 => {
            if bits != 8 {
                return Err(DocsightError::UnsupportedFeature {
                    feature: format!("PDF TIFF predictor with {bits} bits per component"),
                });
            }
            if row_length == 0 {
                return Err(malformed(
                    "TIFF predictor data is not a whole number of rows",
                ));
            }
            Ok(Box::new(TiffPredictorReader::new(
                reader, colors, row_length,
            )))
        }
        10..=15 => {
            if row_length == 0 {
                return Err(malformed("PNG predictor row length must be positive"));
            }
            Ok(Box::new(PngPredictorReader::new(
                reader,
                bytes_per_pixel,
                row_length,
            )))
        }
        other => Err(DocsightError::UnsupportedFeature {
            feature: format!("PDF stream predictor {other}"),
        }),
    }
}

struct TiffPredictorReader<R: Read> {
    inner: ByteBufReader<R>,
    colors: usize,
    row: Vec<u8>,
    pos: usize,
    len: usize,
    eof: bool,
}

impl<R: Read> TiffPredictorReader<R> {
    fn new(inner: R, colors: usize, row_length: usize) -> Self {
        Self {
            inner: ByteBufReader::new(inner),
            colors,
            row: vec![0_u8; row_length],
            pos: 0,
            len: 0,
            eof: false,
        }
    }
}

impl<R: Read> Read for TiffPredictorReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pos >= self.len {
            if self.eof {
                return Ok(0);
            }
            let has_row = self
                .inner
                .read_exact_or_eof(&mut self.row)
                .map_err(|error| {
                    if error.kind() == io::ErrorKind::UnexpectedEof {
                        filter_io_error(malformed(
                            "TIFF predictor data is not a whole number of rows",
                        ))
                    } else {
                        error
                    }
                })?;
            if !has_row {
                self.eof = true;
                return Ok(0);
            }
            for index in self.colors..self.row.len() {
                self.row[index] = self.row[index].wrapping_add(self.row[index - self.colors]);
            }
            self.pos = 0;
            self.len = self.row.len();
        }
        let available = &self.row[self.pos..self.len];
        let take = available.len().min(buf.len());
        buf[..take].copy_from_slice(&available[..take]);
        self.pos += take;
        Ok(take)
    }
}

struct PngPredictorReader<R: Read> {
    inner: ByteBufReader<R>,
    bytes_per_pixel: usize,
    previous: Vec<u8>,
    current: Vec<u8>,
    pos: usize,
    len: usize,
    eof: bool,
}

impl<R: Read> PngPredictorReader<R> {
    fn new(inner: R, bytes_per_pixel: usize, row_length: usize) -> Self {
        Self {
            inner: ByteBufReader::new(inner),
            bytes_per_pixel,
            previous: vec![0_u8; row_length],
            current: vec![0_u8; row_length],
            pos: 0,
            len: 0,
            eof: false,
        }
    }
}

impl<R: Read> Read for PngPredictorReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pos >= self.len {
            if self.eof {
                return Ok(0);
            }
            let Some(tag) = self.inner.next_byte()? else {
                self.eof = true;
                return Ok(0);
            };
            let has_row = self
                .inner
                .read_exact_or_eof(&mut self.current)
                .map_err(|error| {
                    if error.kind() == io::ErrorKind::UnexpectedEof {
                        filter_io_error(malformed(
                            "PNG predictor data is not a whole number of rows",
                        ))
                    } else {
                        error
                    }
                })?;
            if !has_row {
                return Err(filter_io_error(malformed(
                    "PNG predictor data is not a whole number of rows",
                )));
            }
            unfilter_png_row(tag, &mut self.current, &self.previous, self.bytes_per_pixel)
                .map_err(filter_io_error)?;
            self.previous.copy_from_slice(&self.current);
            self.pos = 0;
            self.len = self.current.len();
        }
        let available = &self.current[self.pos..self.len];
        let take = available.len().min(buf.len());
        buf[..take].copy_from_slice(&available[..take]);
        self.pos += take;
        Ok(take)
    }
}

fn unfilter_png_row(
    tag: u8,
    current: &mut [u8],
    previous: &[u8],
    bytes_per_pixel: usize,
) -> Result<(), DocsightError> {
    let row_length = current.len();
    match tag {
        0 => {}
        1 => {
            for index in bytes_per_pixel..row_length {
                current[index] = current[index].wrapping_add(current[index - bytes_per_pixel]);
            }
        }
        2 => {
            for index in 0..row_length {
                current[index] = current[index].wrapping_add(previous[index]);
            }
        }
        3 => {
            for index in 0..row_length {
                let left = if index >= bytes_per_pixel {
                    u16::from(current[index - bytes_per_pixel])
                } else {
                    0
                };
                let up = u16::from(previous[index]);
                current[index] = current[index].wrapping_add(((left + up) / 2) as u8);
            }
        }
        4 => {
            for index in 0..row_length {
                let left = if index >= bytes_per_pixel {
                    current[index - bytes_per_pixel]
                } else {
                    0
                };
                let up = previous[index];
                let up_left = if index >= bytes_per_pixel {
                    previous[index - bytes_per_pixel]
                } else {
                    0
                };
                current[index] = current[index].wrapping_add(paeth(left, up, up_left));
            }
        }
        other => {
            return Err(malformed(format!("invalid PNG predictor tag {other}")));
        }
    }
    Ok(())
}

fn predictor_geometry(
    colors: usize,
    bits: usize,
    columns: usize,
) -> Result<(usize, usize), DocsightError> {
    let bits_per_pixel = colors
        .checked_mul(bits)
        .ok_or_else(|| malformed("DecodeParms predictor bits per pixel overflows"))?;
    let bytes_per_pixel = bits_per_pixel.div_ceil(8).max(1);
    let bits_per_row = bits_per_pixel
        .checked_mul(columns)
        .ok_or_else(|| malformed("DecodeParms predictor row length overflows"))?;
    let row_length = bits_per_row.div_ceil(8);
    Ok((bytes_per_pixel, row_length))
}

#[cfg(test)]
fn apply_png_predictor(
    data: Vec<u8>,
    bytes_per_pixel: usize,
    row_length: usize,
) -> Result<Vec<u8>, DocsightError> {
    if row_length == 0 {
        return Err(malformed("PNG predictor row length must be positive"));
    }
    let stride = row_length
        .checked_add(1)
        .ok_or_else(|| malformed("PNG predictor row stride overflows"))?;
    if !data.len().is_multiple_of(stride) {
        return Err(malformed(
            "PNG predictor data is not a whole number of rows",
        ));
    }
    let mut reader = PngPredictorReader::new(Cursor::new(data), bytes_per_pixel, row_length);
    read_stream_to_vec(&mut reader)
}

fn paeth(left: u8, up: u8, up_left: u8) -> u8 {
    let predictor = i16::from(left) + i16::from(up) - i16::from(up_left);
    let distance_left = (predictor - i16::from(left)).abs();
    let distance_up = (predictor - i16::from(up)).abs();
    let distance_up_left = (predictor - i16::from(up_left)).abs();
    if distance_left <= distance_up && distance_left <= distance_up_left {
        left
    } else if distance_up <= distance_up_left {
        up
    } else {
        up_left
    }
}

fn output_limit(limit: u64) -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "decoded PDF content bytes".to_owned(),
        limit,
    }
}

fn ascii85_group(group: &[u8; 5], len: usize) -> Result<[u8; 4], DocsightError> {
    let mut value = 0_u32;
    for symbol in group.iter().take(len) {
        value = value
            .checked_mul(85)
            .and_then(|value| value.checked_add(u32::from(*symbol)))
            .ok_or_else(|| malformed("ASCII85Decode group overflows 32 bits"))?;
    }
    Ok(value.to_be_bytes())
}

#[cfg(test)]
fn lzw_decode(data: &[u8], early_change: bool) -> Result<Vec<u8>, DocsightError> {
    lzw_decode_with_limit(data, early_change, MAX_FLATE_OUTPUT_BYTES)
}

#[cfg(test)]
fn lzw_decode_with_limit(
    data: &[u8],
    early_change: bool,
    max_output_bytes: u64,
) -> Result<Vec<u8>, DocsightError> {
    let mut reader = BoundedReader::new(
        LzwReader::new(Cursor::new(data), early_change),
        max_output_bytes,
    );
    read_stream_to_vec(&mut reader)
}

#[cfg(test)]
fn ascii85_decode(data: &[u8]) -> Result<Vec<u8>, DocsightError> {
    ascii85_decode_with_limit(data, MAX_FLATE_OUTPUT_BYTES)
}

#[cfg(test)]
fn ascii85_decode_with_limit(data: &[u8], max_output_bytes: u64) -> Result<Vec<u8>, DocsightError> {
    let mut reader = BoundedReader::new(Ascii85Reader::new(Cursor::new(data)), max_output_bytes);
    read_stream_to_vec(&mut reader)
}

#[cfg(test)]
mod tests {
    use super::lzw_decode;
    use docsight_core::DocsightError;
    use std::io::{Cursor, Read};

    fn pack_lzw_codes(codes: &[(u16, u8)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut current = 0_u8;
        let mut filled = 0_u8;
        for &(code, width) in codes {
            for bit in (0..width).rev() {
                current = (current << 1) | u8::from((code >> bit) & 1 != 0);
                filled += 1;
                if filled == 8 {
                    bytes.push(current);
                    current = 0;
                    filled = 0;
                }
            }
        }
        if filled > 0 {
            bytes.push(current << (8 - filled));
        }
        bytes
    }

    #[test]
    fn lzw_clear_restores_nine_bit_codes_after_every_width_transition() -> Result<(), DocsightError>
    {
        for early_change in [false, true] {
            for grown_width in 10..=12 {
                let mut codes = vec![(256, 9)];
                let mut count = 0;
                for width in 9..grown_width {
                    let new_count = (1 << width) - 257 - usize::from(early_change);
                    codes.extend(std::iter::repeat_n((65, width), new_count - count));
                    count = new_count;
                }
                codes.extend([(256, grown_width), (66, 9), (67, 9), (257, 9)]);
                let mut expected = vec![65; count];
                expected.extend_from_slice(b"BC");
                assert_eq!(
                    lzw_decode(&pack_lzw_codes(&codes), early_change)?,
                    expected,
                    "early_change={early_change}, grown_width={grown_width}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn lzw_clear_discards_previous_dictionary_entries() {
        let codes = [(256, 9), (65, 9), (66, 9), (256, 9), (258, 9), (257, 9)];
        assert!(matches!(
            lzw_decode(&pack_lzw_codes(&codes), true),
            Err(DocsightError::MalformedDocument { .. })
        ));
    }

    #[test]
    fn lzw_slab_decodes_kwkwk_multi_kb_and_enforces_limits() -> Result<(), DocsightError> {
        let kwkwk = [(256, 9), (65, 9), (258, 9), (259, 9), (260, 9), (257, 9)];
        assert_eq!(lzw_decode(&pack_lzw_codes(&kwkwk), true)?, vec![65; 10]);

        for early_change in [false, true] {
            let mut codes = vec![(256, 9), (65, 9)];
            let mut table_len = 258_usize;
            let mut width = 9_u8;
            let mut expected = vec![65_u8];
            let mut next_code = 258_u16;
            for step in 0..300_usize {
                let target_code = if step < 80 {
                    next_code
                } else {
                    65 + (step % 26) as u16
                };
                let offset = usize::from(early_change);
                while width < 12 && table_len >= (1_usize << width).saturating_sub(offset) {
                    width += 1;
                }
                if target_code == next_code && table_len < 4096 {
                    let prev_len = step + 1;
                    expected.extend(std::iter::repeat_n(65_u8, prev_len + 1));
                    codes.push((target_code, width));
                    table_len += 1;
                    next_code += 1;
                } else {
                    expected.push((65 + (step % 26)) as u8);
                    codes.push((target_code, width));
                    if table_len < 4096 {
                        table_len += 1;
                    }
                }
            }
            codes.push((257, width));
            let decoded = lzw_decode(&pack_lzw_codes(&codes), early_change)?;
            assert_eq!(decoded, expected);
            assert!(decoded.len() > 2048);
        }

        let limited = [(256, 9), (65, 9), (258, 9), (259, 9), (257, 9)];
        let packed = pack_lzw_codes(&limited);
        assert_eq!(super::lzw_decode_with_limit(&packed, true, 6)?, vec![65; 6]);
        assert!(matches!(
            super::lzw_decode_with_limit(&packed, true, 5),
            Err(DocsightError::ResourceLimit { limit: 5, .. })
        ));
        let undefined = [(256, 9), (259, 9), (257, 9)];
        assert!(matches!(
            lzw_decode(&pack_lzw_codes(&undefined), true),
            Err(DocsightError::MalformedDocument { .. })
        ));
        Ok(())
    }

    #[test]
    fn ascii85_rejects_missing_or_incomplete_terminator() {
        assert!(matches!(
            super::ascii85_decode(b"!!!!"),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            super::ascii85_decode(b"!!!!~"),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            super::ascii85_decode(b"!!!!~ "),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            super::ascii85_decode(b"!!!!~x"),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            super::ascii85_decode(b"!z~>"),
            Err(DocsightError::MalformedDocument { .. })
        ));
    }

    #[test]
    fn ascii85_enforces_output_limit_for_zero_runs_and_groups() -> Result<(), DocsightError> {
        assert_eq!(
            super::ascii85_decode_with_limit(b"z~>", 4)?,
            vec![0, 0, 0, 0]
        );
        assert!(matches!(
            super::ascii85_decode_with_limit(b"z~>", 3),
            Err(DocsightError::ResourceLimit { limit: 3, .. })
        ));
        assert!(matches!(
            super::ascii85_decode_with_limit(b"zz~>", 4),
            Err(DocsightError::ResourceLimit { limit: 4, .. })
        ));
        assert_eq!(
            super::ascii85_decode_with_limit(b"!!!!!~>", 4)?,
            vec![0, 0, 0, 0]
        );
        assert!(matches!(
            super::ascii85_decode_with_limit(b"!!!!!\"\"~>", 4),
            Err(DocsightError::ResourceLimit { limit: 4, .. })
        ));
        assert_eq!(
            super::ascii85_decode_with_limit(b"!!!!!\"\"~>", 5)?.len(),
            5
        );
        Ok(())
    }

    #[test]
    fn predictor_geometry_and_png_predictor_reject_overflow() -> Result<(), DocsightError> {
        assert!(matches!(
            super::predictor_geometry(usize::MAX, 2, 1),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            super::predictor_geometry(4, 8, usize::MAX),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            super::apply_png_predictor(vec![0, 1], 1, usize::MAX),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert_eq!(super::predictor_geometry(3, 8, 2)?, (3, 6));
        assert_eq!(
            super::apply_png_predictor(vec![1, 10, 20, 30, 2, 1, 2, 3], 1, 3)?,
            vec![10, 30, 60, 11, 32, 63]
        );
        Ok(())
    }

    #[test]
    fn predictors_preserve_upstream_resource_limit_errors() {
        let tiff_input = super::BoundedReader::new(Cursor::new(vec![1_u8, 2, 3, 4, 5]), 3);
        let mut tiff_reader = super::TiffPredictorReader::new(tiff_input, 1, 4);
        let mut out = [0_u8; 4];
        let tiff_err = tiff_reader
            .read(&mut out)
            .err()
            .map(|error| super::unwrap_stream_io_error(error, "TIFF predictor"));
        assert!(matches!(
            tiff_err,
            Some(DocsightError::ResourceLimit { limit: 3, .. })
        ));

        let png_input = super::BoundedReader::new(Cursor::new(vec![0_u8, 1, 2, 3, 4, 5]), 4);
        let mut png_reader = super::PngPredictorReader::new(png_input, 1, 4);
        let png_err = png_reader
            .read(&mut out)
            .err()
            .map(|error| super::unwrap_stream_io_error(error, "PNG predictor"));
        assert!(matches!(
            png_err,
            Some(DocsightError::ResourceLimit { limit: 4, .. })
        ));

        let tiff_short = super::TiffPredictorReader::new(Cursor::new(vec![1_u8, 2]), 1, 4);
        let mut short_reader = tiff_short;
        let short_err = short_reader
            .read(&mut out)
            .err()
            .map(|error| super::unwrap_stream_io_error(error, "TIFF predictor"));
        assert!(matches!(
            short_err,
            Some(DocsightError::MalformedDocument { .. })
        ));
    }
}
