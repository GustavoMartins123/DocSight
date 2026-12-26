use crate::syntax::{StreamValue, Value, malformed};
use docsight_core::DocsightError;
use std::collections::BTreeMap;
use std::io::{Read, Take};

const MAX_FLATE_OUTPUT_BYTES: u64 = docsight_core::MAX_INSPECT_BYTES;
const MAX_PREDICTOR_COLUMNS: usize = 1 << 20;

pub(crate) fn decode_stream(stream: &StreamValue, source: &[u8]) -> Result<Vec<u8>, DocsightError> {
    decode_filtered(
        &stream.dict,
        stream.data.as_bytes(source)?,
        &indirect_unsupported,
    )
}

pub(crate) fn decode_stream_without_final_filter(
    stream: &StreamValue,
    source: &[u8],
) -> Result<Vec<u8>, DocsightError> {
    let mut dict = stream.dict.clone();
    let filter_value = dict.get("Filter").cloned();
    match filter_value {
        None | Some(Value::Null) => {}
        Some(Value::Name(_)) => {
            dict.insert("Filter".to_owned(), Value::Null);
            dict.insert("DecodeParms".to_owned(), Value::Null);
        }
        Some(Value::Array(values)) if !values.is_empty() => {
            let filter_count = values.len();
            let parms_value = dict.get("DecodeParms").cloned();
            let mut kept = values;
            kept.pop();
            if kept.is_empty() {
                dict.insert("Filter".to_owned(), Value::Null);
            } else {
                dict.insert("Filter".to_owned(), Value::Array(kept));
            }
            match parms_value {
                Some(Value::Array(mut parms)) if parms.len() == filter_count => {
                    parms.pop();
                    dict.insert("DecodeParms".to_owned(), Value::Array(parms));
                }
                _ => {
                    dict.insert("DecodeParms".to_owned(), Value::Null);
                }
            }
        }
        Some(Value::Ref(_)) => {
            return Err(DocsightError::UnsupportedFeature {
                feature: "PDF stream Filter given indirectly".to_owned(),
            });
        }
        _ => {
            return Err(crate::syntax::malformed(
                "stream Filter must be a name or an array",
            ));
        }
    }
    decode_filtered(&dict, stream.data.as_bytes(source)?, &indirect_unsupported)
}

fn indirect_unsupported(_: &Value) -> Result<Value, DocsightError> {
    Err(DocsightError::UnsupportedFeature {
        feature: "PDF stream Filter or DecodeParms given indirectly".to_owned(),
    })
}

fn decode_filtered(
    dict: &BTreeMap<String, Value>,
    data: &[u8],
    resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
) -> Result<Vec<u8>, DocsightError> {
    let filter = match dict.get("Filter") {
        None | Some(Value::Null) => return Ok(data.to_vec()),
        Some(Value::Ref(_)) => {
            let resolved = resolve(dict.get("Filter").unwrap_or(&Value::Null))?;
            return decode_filtered(&with_key(dict, "Filter", resolved), data, resolve);
        }
        Some(value) => value.clone(),
    };
    let parms = match dict.get("DecodeParms") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Ref(_)) => resolve(dict.get("DecodeParms").unwrap_or(&Value::Null))?,
        Some(value) => value.clone(),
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
    let parms = match parms {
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

    let mut output = data.to_vec();
    for (name, parm) in names.iter().zip(parms) {
        let parm = match parm {
            Value::Ref(_) => resolve(&parm)?,
            other => other,
        };
        output = match name.as_str() {
            "FlateDecode" | "Fl" => inflate_zlib(&output)?,
            "ASCII85Decode" | "A85" => ascii85_decode(&output)?,
            "ASCIIHexDecode" | "AHx" => ascii_hex_decode(&output)?,
            "LZWDecode" | "LZW" => {
                let early_change = match &parm {
                    Value::Dict(dict) => match dict.get("EarlyChange") {
                        Some(Value::Ref(_)) => {
                            match resolve(dict.get("EarlyChange").unwrap_or(&Value::Null))? {
                                Value::Int(value) => value != 0,
                                Value::Null => true,
                                _ => return Err(malformed("EarlyChange must be an integer")),
                            }
                        }
                        Some(Value::Int(value)) => *value != 0,
                        Some(Value::Null) | None => true,
                        _ => return Err(malformed("EarlyChange must be an integer")),
                    },
                    Value::Null => true,
                    _ => return Err(malformed("DecodeParms must be a dictionary")),
                };
                lzw_decode(&output, early_change)?
            }
            "RunLengthDecode" | "RL" => run_length_decode(&output)?,
            other => {
                return Err(DocsightError::UnsupportedFeature {
                    feature: format!("PDF stream filter {other}"),
                });
            }
        };
        output = apply_predictor(&parm, output, resolve)?;
    }
    Ok(output)
}

fn with_key(dict: &BTreeMap<String, Value>, key: &str, value: Value) -> BTreeMap<String, Value> {
    let mut updated = dict.clone();
    updated.insert(key.to_owned(), value);
    updated
}

fn integer(
    parms: &BTreeMap<String, Value>,
    key: &str,
    default: i64,
    resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
) -> Result<i64, DocsightError> {
    let Some(value) = parms.get(key) else {
        return Ok(default);
    };
    let value = match value {
        Value::Ref(_) => resolve(value)?,
        other => other.clone(),
    };
    match value {
        Value::Int(number) => Ok(number),
        Value::Null => Ok(default),
        _ => Err(malformed(format!("DecodeParms {key} must be an integer"))),
    }
}

fn apply_predictor(
    parms: &Value,
    data: Vec<u8>,
    resolve: &impl Fn(&Value) -> Result<Value, DocsightError>,
) -> Result<Vec<u8>, DocsightError> {
    let Value::Dict(parms) = parms else {
        return Ok(data);
    };
    let predictor = integer(parms, "Predictor", 1, resolve)?;
    if predictor <= 1 {
        return Ok(data);
    }
    let colors = integer(parms, "Colors", 1, resolve)?;
    let bits = integer(parms, "BitsPerComponent", 8, resolve)?;
    let columns = integer(parms, "Columns", 1, resolve)?;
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
        2 => apply_tiff_predictor(data, colors, bits, row_length),
        10..=15 => apply_png_predictor(data, bytes_per_pixel, row_length),
        other => Err(DocsightError::UnsupportedFeature {
            feature: format!("PDF stream predictor {other}"),
        }),
    }
}

fn apply_tiff_predictor(
    mut data: Vec<u8>,
    colors: usize,
    bits: usize,
    row_length: usize,
) -> Result<Vec<u8>, DocsightError> {
    if bits != 8 {
        return Err(DocsightError::UnsupportedFeature {
            feature: format!("PDF TIFF predictor with {bits} bits per component"),
        });
    }
    if row_length == 0 || !data.len().is_multiple_of(row_length) {
        return Err(malformed(
            "TIFF predictor data is not a whole number of rows",
        ));
    }
    for row in data.chunks_mut(row_length) {
        for index in colors..row.len() {
            row[index] = row[index].wrapping_add(row[index - colors]);
        }
    }
    Ok(data)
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
    let rows = data.len() / stride;
    let output_len = rows
        .checked_mul(row_length)
        .ok_or_else(|| malformed("PNG predictor output size overflows"))?;
    if output_len as u64 > MAX_FLATE_OUTPUT_BYTES {
        return Err(output_limit(MAX_FLATE_OUTPUT_BYTES));
    }
    let mut output = vec![0_u8; output_len];
    let mut previous = vec![0_u8; row_length];
    for (row_bytes, current) in data
        .chunks_exact(stride)
        .zip(output.chunks_exact_mut(row_length))
    {
        let tag = row_bytes[0];
        let source = &row_bytes[1..];
        current.copy_from_slice(source);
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
        previous.copy_from_slice(current);
    }
    Ok(output)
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

pub(crate) fn inflate_zlib(data: &[u8]) -> Result<Vec<u8>, DocsightError> {
    let bounded: Take<flate2::read::ZlibDecoder<&[u8]>> =
        flate2::read::ZlibDecoder::new(data).take(MAX_FLATE_OUTPUT_BYTES + 1);
    let mut decoder = bounded;
    let mut output = Vec::new();
    decoder
        .read_to_end(&mut output)
        .map_err(|error| DocsightError::MalformedDocument {
            message: format!("FlateDecode stream is invalid: {error}"),
        })?;
    if output.len() as u64 > MAX_FLATE_OUTPUT_BYTES {
        return Err(DocsightError::ResourceLimit {
            resource: "decoded PDF content bytes".to_owned(),
            limit: MAX_FLATE_OUTPUT_BYTES,
        });
    }
    Ok(output)
}

const LZW_CLEAR_CODE: u16 = 256;
const LZW_EOD_CODE: u16 = 257;
const LZW_TABLE_SIZE: usize = 4096;
const LZW_NO_PREFIX: u16 = u16::MAX;

fn lzw_decode(data: &[u8], early_change: bool) -> Result<Vec<u8>, DocsightError> {
    lzw_decode_with_limit(data, early_change, MAX_FLATE_OUTPUT_BYTES)
}

fn lzw_decode_with_limit(
    data: &[u8],
    early_change: bool,
    max_output_bytes: u64,
) -> Result<Vec<u8>, DocsightError> {
    let mut reader = LzwCodeReader::new(data);
    let mut out = Vec::new();
    let mut prefix = [LZW_NO_PREFIX; LZW_TABLE_SIZE];
    let mut suffix = [0_u8; LZW_TABLE_SIZE];
    let mut decode_stack = [0_u8; LZW_TABLE_SIZE];
    for (value, slot) in suffix.iter_mut().enumerate().take(256) {
        *slot = value as u8;
    }
    let mut table_len = 258_usize;
    let mut prev_code: Option<u16> = None;
    let mut prev_first = 0_u8;
    while let Some(code) = reader.next_code()? {
        match code {
            LZW_CLEAR_CODE => {
                table_len = 258;
                prev_code = None;
                reader.width = 9;
            }
            LZW_EOD_CODE => break,
            _ => {
                let mut stack_len = 0_usize;
                let mut cursor = if (code as usize) < table_len {
                    code
                } else if code as usize == table_len {
                    let Some(prev) = prev_code else {
                        return Err(malformed("LZWDecode stream references an undefined code"));
                    };
                    decode_stack[0] = prev_first;
                    stack_len = 1;
                    prev
                } else {
                    return Err(malformed("LZWDecode stream references an undefined code"));
                };
                while cursor != LZW_NO_PREFIX {
                    let index = usize::from(cursor);
                    if index >= table_len || stack_len >= LZW_TABLE_SIZE {
                        return Err(malformed("LZWDecode stream references an undefined code"));
                    }
                    decode_stack[stack_len] = suffix[index];
                    stack_len += 1;
                    cursor = prefix[index];
                }
                if stack_len == 0 {
                    return Err(malformed("LZWDecode stream references an undefined code"));
                }
                let first_byte = decode_stack[stack_len - 1];
                ensure_output_capacity(out.len(), stack_len, max_output_bytes)?;
                let decoded = &mut decode_stack[..stack_len];
                decoded.reverse();
                out.extend_from_slice(decoded);
                if let Some(prev) = prev_code
                    && table_len < LZW_TABLE_SIZE
                {
                    prefix[table_len] = prev;
                    suffix[table_len] = first_byte;
                    table_len += 1;
                }
                prev_code = Some(code);
                prev_first = first_byte;
            }
        }
        reader.observe_table(table_len, early_change);
    }
    Ok(out)
}

struct LzwCodeReader<'a> {
    data: &'a [u8],
    byte_index: usize,
    bit_buf: u64,
    bit_count: u8,
    width: u8,
}

impl<'a> LzwCodeReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_index: 0,
            bit_buf: 0,
            bit_count: 0,
            width: 9,
        }
    }

    fn refill(&mut self) {
        while self.bit_count <= 56 && self.byte_index < self.data.len() {
            self.bit_buf = (self.bit_buf << 8) | u64::from(self.data[self.byte_index]);
            self.byte_index += 1;
            self.bit_count += 8;
        }
    }

    fn next_code(&mut self) -> Result<Option<u16>, DocsightError> {
        self.refill();
        if self.bit_count < self.width {
            if self.bit_count < 8 {
                return Ok(None);
            }
            return Err(malformed("LZWDecode stream ends inside a code"));
        }
        let shift = self.bit_count - self.width;
        let mask = (1_u64 << self.width) - 1;
        let code = ((self.bit_buf >> shift) & mask) as u16;
        self.bit_count = shift;
        self.bit_buf &= (1_u64 << shift) - 1;
        Ok(Some(code))
    }

    fn observe_table(&mut self, table_len: usize, early_change: bool) {
        let offset = usize::from(early_change);
        while self.width < 12 && table_len >= (1_usize << self.width).saturating_sub(offset) {
            self.width += 1;
        }
    }
}

fn run_length_decode(data: &[u8]) -> Result<Vec<u8>, DocsightError> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < data.len() {
        let length = data[index];
        index += 1;
        match length {
            128 => return Ok(out),
            0..=127 => {
                let count = usize::from(length) + 1;
                let end = index
                    .checked_add(count)
                    .ok_or_else(|| malformed("RunLengthDecode stream overflows"))?;
                if end > data.len() {
                    return Err(malformed("RunLengthDecode stream is truncated"));
                }
                out.extend_from_slice(&data[index..end]);
                index = end;
            }
            _ => {
                let Some(byte) = data.get(index) else {
                    return Err(malformed("RunLengthDecode stream is truncated"));
                };
                index += 1;
                let count = 257 - usize::from(length);
                out.extend(std::iter::repeat_n(*byte, count));
            }
        }
        if out.len() as u64 > MAX_FLATE_OUTPUT_BYTES {
            return Err(DocsightError::ResourceLimit {
                resource: "decoded PDF content bytes".to_owned(),
                limit: MAX_FLATE_OUTPUT_BYTES,
            });
        }
    }
    Ok(out)
}

fn ascii_hex_decode(data: &[u8]) -> Result<Vec<u8>, DocsightError> {
    let mut out = Vec::new();
    let mut high: Option<u8> = None;
    for byte in data {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if *byte == b'>' {
            break;
        }
        let nibble = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => return Err(malformed("ASCIIHexDecode stream has a non-hex byte")),
        };
        match high.take() {
            None => high = Some(nibble),
            Some(first) => out.push((first << 4) | nibble),
        }
    }
    if let Some(first) = high {
        out.push(first << 4);
    }
    Ok(out)
}

fn output_limit(limit: u64) -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "decoded PDF content bytes".to_owned(),
        limit,
    }
}

fn ensure_output_capacity(
    current_len: usize,
    added: usize,
    max_output_bytes: u64,
) -> Result<(), DocsightError> {
    let next_len = current_len
        .checked_add(added)
        .ok_or_else(|| output_limit(max_output_bytes))?;
    if next_len as u64 > max_output_bytes {
        return Err(output_limit(max_output_bytes));
    }
    Ok(())
}

fn ascii85_decode(data: &[u8]) -> Result<Vec<u8>, DocsightError> {
    ascii85_decode_with_limit(data, MAX_FLATE_OUTPUT_BYTES)
}

fn ascii85_decode_with_limit(data: &[u8], max_output_bytes: u64) -> Result<Vec<u8>, DocsightError> {
    let mut body = data;
    if body.starts_with(b"<~") {
        body = &body[2..];
    }
    let mut out = Vec::new();
    let mut group = [0_u8; 5];
    let mut filled = 0_usize;
    let mut finished = false;
    let mut index = 0_usize;
    while index < body.len() {
        let byte = body[index];
        index += 1;
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'~' {
            if body.get(index) != Some(&b'>') {
                return Err(malformed(
                    "ASCII85Decode stream has an invalid end-of-data marker",
                ));
            }
            finished = true;
            break;
        }
        if byte == b'z' && filled == 0 {
            ensure_output_capacity(out.len(), 4, max_output_bytes)?;
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if !(b'!'..=b'u').contains(&byte) {
            return Err(malformed("ASCII85Decode stream has an invalid byte"));
        }
        group[filled] = byte - b'!';
        filled += 1;
        if filled == 5 {
            ensure_output_capacity(out.len(), 4, max_output_bytes)?;
            out.extend_from_slice(&ascii85_group(&group, 5)?);
            filled = 0;
        }
    }
    if !finished {
        return Err(malformed(
            "ASCII85Decode stream is missing its ~> terminator",
        ));
    }
    if filled == 1 {
        return Err(malformed("ASCII85Decode stream ends with a single symbol"));
    }
    if filled > 1 {
        let mut padded = group;
        for slot in padded.iter_mut().skip(filled) {
            *slot = 84;
        }
        let decoded = ascii85_group(&padded, 5)?;
        ensure_output_capacity(out.len(), filled - 1, max_output_bytes)?;
        out.extend_from_slice(&decoded[..filled - 1]);
    }
    Ok(out)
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
mod tests {
    use super::lzw_decode;
    use docsight_core::DocsightError;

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
}
