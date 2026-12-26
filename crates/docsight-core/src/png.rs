use crate::DocsightError;
use std::io::{Read, Write};

const SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const CHANNELS: usize = 3;
const DEFLATE_LEVEL: u32 = 6;

pub fn encode_png(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, DocsightError> {
    let pixel_width = usize::try_from(width).map_err(|_| png_limit())?;
    let row_bytes = pixel_width.checked_mul(CHANNELS).ok_or_else(png_limit)?;
    let expected = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(png_limit)?;
    if pixels.len() != expected {
        return Err(DocsightError::InvalidArgument {
            message: "PNG pixel buffer does not match the declared dimensions".to_owned(),
        });
    }
    let mut raw = Vec::with_capacity(expected.saturating_add(height as usize));
    let mut previous = vec![0_u8; row_bytes];
    for row in pixels.chunks_exact(row_bytes) {
        let best = select_best_filter(row, &previous);
        raw.push(best);
        filter_row(best, row, &previous, &mut raw);
        previous.copy_from_slice(row);
    }
    let compressed = deflate(&raw)?;
    let mut png = Vec::with_capacity(SIGNATURE.len() + 25 + 12 + compressed.len() + 12);
    png.extend_from_slice(&SIGNATURE);
    let mut header = [0_u8; 13];
    header[0..4].copy_from_slice(&width.to_be_bytes());
    header[4..8].copy_from_slice(&height.to_be_bytes());
    header[8..13].copy_from_slice(&[8, 2, 0, 0, 0]);
    append_chunk(&mut png, b"IHDR", &header)?;
    append_chunk(&mut png, b"IDAT", &compressed)?;
    append_chunk(&mut png, b"IEND", &[])?;
    Ok(png)
}

fn select_best_filter(row: &[u8], previous: &[u8]) -> u8 {
    let mut scores = [0_u64; 5];
    let head = CHANNELS.min(row.len());
    for index in 0..head {
        let byte = row[index];
        let upper = previous[index];
        let average = upper / 2;
        let predicted = paeth(0, upper, 0);
        scores[0] += abs_signed_byte(byte);
        scores[1] += abs_signed_byte(byte);
        scores[2] += abs_signed_byte(byte.wrapping_sub(upper));
        scores[3] += abs_signed_byte(byte.wrapping_sub(average));
        scores[4] += abs_signed_byte(byte.wrapping_sub(predicted));
    }
    for index in head..row.len() {
        let byte = row[index];
        let left = row[index - CHANNELS];
        let upper = previous[index];
        let upper_left = previous[index - CHANNELS];
        let average = ((u16::from(left) + u16::from(upper)) / 2) as u8;
        let predicted = paeth(left, upper, upper_left);
        scores[0] += abs_signed_byte(byte);
        scores[1] += abs_signed_byte(byte.wrapping_sub(left));
        scores[2] += abs_signed_byte(byte.wrapping_sub(upper));
        scores[3] += abs_signed_byte(byte.wrapping_sub(average));
        scores[4] += abs_signed_byte(byte.wrapping_sub(predicted));
    }
    let mut best = 0_u8;
    let mut best_score = scores[0];
    for (index, &score) in scores.iter().enumerate().skip(1) {
        if score < best_score {
            best_score = score;
            best = index as u8;
        }
    }
    best
}

fn abs_signed_byte(byte: u8) -> u64 {
    u64::from((byte as i8 as i16).unsigned_abs())
}

fn filter_row(filter: u8, row: &[u8], previous: &[u8], output: &mut Vec<u8>) {
    let head = CHANNELS.min(row.len());
    match filter {
        1 => {
            output.extend_from_slice(&row[..head]);
            for index in head..row.len() {
                output.push(row[index].wrapping_sub(row[index - CHANNELS]));
            }
        }
        2 => {
            for (byte, &upper) in row.iter().zip(previous.iter()) {
                output.push(byte.wrapping_sub(upper));
            }
        }
        3 => {
            for index in 0..head {
                output.push(row[index].wrapping_sub(previous[index] / 2));
            }
            for index in head..row.len() {
                let left = row[index - CHANNELS];
                let average = ((u16::from(left) + u16::from(previous[index])) / 2) as u8;
                output.push(row[index].wrapping_sub(average));
            }
        }
        4 => {
            for index in 0..head {
                output.push(row[index].wrapping_sub(paeth(0, previous[index], 0)));
            }
            for index in head..row.len() {
                let left = row[index - CHANNELS];
                let upper = previous[index];
                let upper_left = previous[index - CHANNELS];
                output.push(row[index].wrapping_sub(paeth(left, upper, upper_left)));
            }
        }
        _ => output.extend_from_slice(row),
    }
}

fn paeth(left: u8, upper: u8, upper_left: u8) -> u8 {
    let left = i32::from(left);
    let upper = i32::from(upper);
    let upper_left = i32::from(upper_left);
    let estimate = left + upper - upper_left;
    let distance_left = (estimate - left).abs();
    let distance_upper = (estimate - upper).abs();
    let distance_upper_left = (estimate - upper_left).abs();
    if distance_left <= distance_upper && distance_left <= distance_upper_left {
        left as u8
    } else if distance_upper <= distance_upper_left {
        upper as u8
    } else {
        upper_left as u8
    }
}

fn deflate(bytes: &[u8]) -> Result<Vec<u8>, DocsightError> {
    let mut encoder =
        flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(DEFLATE_LEVEL));
    encoder
        .write_all(bytes)
        .and_then(|()| encoder.finish())
        .map_err(|error| DocsightError::BackendFailure {
            backend: "deflate".to_owned(),
            message: error.to_string(),
        })
}

fn append_chunk(output: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) -> Result<(), DocsightError> {
    let length = u32::try_from(data.len()).map_err(|_| png_limit())?;
    output.extend_from_slice(&length.to_be_bytes());
    output.extend_from_slice(kind);
    output.extend_from_slice(data);
    output.extend_from_slice(&chunk_crc32(kind, data).to_be_bytes());
    Ok(())
}

fn chunk_crc32(kind: &[u8], data: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(kind);
    hasher.update(data);
    hasher.finalize()
}

fn png_limit() -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "PNG pixel bytes".to_owned(),
        limit: u64::from(u32::MAX),
    }
}

pub const MAX_IMAGE_PIXELS: u64 = 40_000_000;
const MAX_IMAGE_RAW_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl DecodedImage {
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let index = usize::try_from(y)
            .ok()?
            .checked_mul(usize::try_from(self.width).ok()?)?
            .checked_add(usize::try_from(x).ok()?)?
            .checked_mul(4)?;
        let slice = self.rgba.get(index..index + 4)?;
        Some([slice[0], slice[1], slice[2], slice[3]])
    }
}

struct ImageHeader {
    width: u32,
    height: u32,
    color_type: u8,
    channels: usize,
    row_bytes: usize,
    rgba_row_bytes: usize,
    rgba_bytes: usize,
}

struct PngChunk<'a> {
    kind: &'a [u8],
    data: &'a [u8],
    next_cursor: usize,
}

fn read_chunk<'a>(bytes: &'a [u8], cursor: usize) -> Result<PngChunk<'a>, DocsightError> {
    let header_end = cursor
        .checked_add(8)
        .ok_or_else(|| malformed_image("chunk header overflows the image"))?;
    if header_end > bytes.len() {
        return Err(malformed_image("truncated PNG chunk header"));
    }
    let length = usize::try_from(u32::from_be_bytes([
        bytes[cursor],
        bytes[cursor + 1],
        bytes[cursor + 2],
        bytes[cursor + 3],
    ]))
    .map_err(|_| malformed_image("chunk length overflows the image"))?;
    let kind = &bytes[cursor + 4..header_end];
    let data_end = header_end
        .checked_add(length)
        .ok_or_else(|| malformed_image("chunk length overflows the image"))?;
    let next_cursor = data_end
        .checked_add(4)
        .ok_or_else(|| malformed_image("chunk CRC overflows the image"))?;
    if next_cursor > bytes.len() {
        return Err(malformed_image("truncated PNG chunk data"));
    }
    let data = &bytes[header_end..data_end];
    let expected_crc = u32::from_be_bytes([
        bytes[data_end],
        bytes[data_end + 1],
        bytes[data_end + 2],
        bytes[data_end + 3],
    ]);
    if chunk_crc32(kind, data) != expected_crc {
        return Err(malformed_image("PNG chunk CRC mismatch"));
    }
    Ok(PngChunk {
        kind,
        data,
        next_cursor,
    })
}

fn parse_ihdr(chunk: &PngChunk<'_>) -> Result<ImageHeader, DocsightError> {
    if chunk.kind != b"IHDR" {
        return Err(malformed_image("PNG must start with an IHDR chunk"));
    }
    if chunk.data.len() != 13 {
        return Err(malformed_image("IHDR chunk has an invalid length"));
    }
    let data = chunk.data;
    let width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    let height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    let bit_depth = data[8];
    let color_type = data[9];
    let compression = data[10];
    let filter = data[11];
    let interlace = data[12];
    if width == 0 || height == 0 {
        return Err(malformed_image("PNG declares a zero dimension"));
    }
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(image_limit("PNG pixels", MAX_IMAGE_PIXELS));
    }
    if compression != 0 {
        return Err(malformed_image("unsupported PNG compression method"));
    }
    if filter != 0 {
        return Err(malformed_image("unsupported PNG filter method"));
    }
    if interlace != 0 {
        return Err(DocsightError::UnsupportedFeature {
            feature: "interlaced PNG image".to_owned(),
        });
    }
    if bit_depth != 8 {
        return Err(DocsightError::UnsupportedFeature {
            feature: format!("PNG bit depth {bit_depth}"),
        });
    }
    let channels = match color_type {
        0 => 1_usize,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        other => {
            return Err(DocsightError::UnsupportedFeature {
                feature: format!("PNG color type {other}"),
            });
        }
    };
    let width_usize = usize::try_from(width).map_err(|_| png_limit())?;
    let height_usize = usize::try_from(height).map_err(|_| png_limit())?;
    let row_bytes = width_usize.checked_mul(channels).ok_or_else(png_limit)?;
    let expected_raw_bytes = row_bytes
        .checked_add(1)
        .and_then(|stride| stride.checked_mul(height_usize))
        .ok_or_else(png_limit)?;
    if expected_raw_bytes as u64 > MAX_IMAGE_RAW_BYTES {
        return Err(image_limit("PNG decoded bytes", MAX_IMAGE_RAW_BYTES));
    }
    let rgba_row_bytes = width_usize.checked_mul(4).ok_or_else(png_limit)?;
    let rgba_bytes = rgba_row_bytes
        .checked_mul(height_usize)
        .ok_or_else(png_limit)?;
    Ok(ImageHeader {
        width,
        height,
        color_type,
        channels,
        row_bytes,
        rgba_row_bytes,
        rgba_bytes,
    })
}

struct IdatChainReader<'a> {
    bytes: &'a [u8],
    cursor: usize,
    current: &'a [u8],
    total_idat_bytes: u64,
    idat_done: bool,
    ended: bool,
    error: Option<DocsightError>,
}

impl<'a> IdatChainReader<'a> {
    fn new(bytes: &'a [u8], first_idat: PngChunk<'a>) -> Result<Self, DocsightError> {
        let initial_bytes = u64::try_from(first_idat.data.len()).map_err(|_| png_limit())?;
        if initial_bytes > MAX_IMAGE_RAW_BYTES {
            return Err(image_limit("PNG compressed bytes", MAX_IMAGE_RAW_BYTES));
        }
        Ok(Self {
            bytes,
            cursor: first_idat.next_cursor,
            current: first_idat.data,
            total_idat_bytes: initial_bytes,
            idat_done: false,
            ended: false,
            error: None,
        })
    }

    fn add_idat_bytes(&mut self, len: usize) -> Result<(), DocsightError> {
        let len_u64 = u64::try_from(len).map_err(|_| png_limit())?;
        let next = self
            .total_idat_bytes
            .checked_add(len_u64)
            .ok_or_else(|| image_limit("PNG compressed bytes", MAX_IMAGE_RAW_BYTES))?;
        if next > MAX_IMAGE_RAW_BYTES {
            return Err(image_limit("PNG compressed bytes", MAX_IMAGE_RAW_BYTES));
        }
        self.total_idat_bytes = next;
        Ok(())
    }

    fn finish_chunks(mut self, consumed_zlib_bytes: u64) -> Result<(), DocsightError> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        while !self.ended {
            if self.cursor >= self.bytes.len() {
                return Err(malformed_image("PNG has no IEND chunk"));
            }
            let chunk = read_chunk(self.bytes, self.cursor)?;
            match chunk.kind {
                b"IDAT" => {
                    if self.idat_done {
                        return Err(malformed_image("IDAT chunks are not consecutive"));
                    }
                    self.add_idat_bytes(chunk.data.len())?;
                }
                b"IEND" => {
                    if !chunk.data.is_empty() {
                        return Err(malformed_image("IEND chunk must be empty"));
                    }
                    self.ended = true;
                }
                b"IHDR" | b"PLTE" | b"tRNS" => {
                    return Err(malformed_image("unexpected chunk after IDAT"));
                }
                _ => {
                    self.idat_done = true;
                }
            }
            self.cursor = chunk.next_cursor;
        }
        if consumed_zlib_bytes != self.total_idat_bytes {
            return Err(malformed_image(
                "PNG image data contains trailing unconsumed bytes",
            ));
        }
        Ok(())
    }
}

impl Read for IdatChainReader<'_> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while self.current.is_empty() {
            if self.idat_done || self.ended {
                return Ok(0);
            }
            if self.cursor >= self.bytes.len() {
                self.error = Some(malformed_image("PNG has no IEND chunk"));
                return Err(std::io::Error::other("missing PNG IEND chunk"));
            }
            let chunk = match read_chunk(self.bytes, self.cursor) {
                Ok(chunk) => chunk,
                Err(error) => {
                    self.error = Some(error);
                    return Err(std::io::Error::other("invalid PNG chunk"));
                }
            };
            self.cursor = chunk.next_cursor;
            match chunk.kind {
                b"IDAT" => {
                    if let Err(error) = self.add_idat_bytes(chunk.data.len()) {
                        self.error = Some(error);
                        return Err(std::io::Error::other("PNG compressed bytes limit exceeded"));
                    }
                    self.current = chunk.data;
                }
                b"IEND" => {
                    if !chunk.data.is_empty() {
                        self.error = Some(malformed_image("IEND chunk must be empty"));
                        return Err(std::io::Error::other("invalid PNG IEND chunk"));
                    }
                    self.idat_done = true;
                    self.ended = true;
                    return Ok(0);
                }
                b"IHDR" | b"PLTE" | b"tRNS" => {
                    self.error = Some(malformed_image("unexpected chunk after IDAT"));
                    return Err(std::io::Error::other("unexpected PNG chunk after IDAT"));
                }
                _ => {
                    self.idat_done = true;
                    return Ok(0);
                }
            }
        }
        let count = output.len().min(self.current.len());
        output[..count].copy_from_slice(&self.current[..count]);
        self.current = &self.current[count..];
        Ok(count)
    }
}

pub fn decode_png(bytes: &[u8]) -> Result<DecodedImage, DocsightError> {
    if bytes.len() < 8 || bytes[..8] != SIGNATURE {
        return Err(malformed_image("data does not start with a PNG signature"));
    }
    let first_chunk = read_chunk(bytes, 8)?;
    let header = parse_ihdr(&first_chunk)?;

    let mut cursor = first_chunk.next_cursor;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut transparency = Transparency::None;
    let mut seen_plte = false;
    let mut seen_trns = false;
    let first_idat = loop {
        if cursor >= bytes.len() {
            return Err(malformed_image("PNG has no IDAT chunk"));
        }
        let chunk = read_chunk(bytes, cursor)?;
        cursor = chunk.next_cursor;
        match chunk.kind {
            b"IHDR" => return Err(malformed_image("duplicate IHDR chunk")),
            b"PLTE" => {
                if seen_plte {
                    return Err(malformed_image("duplicate PLTE chunk"));
                }
                if seen_trns {
                    return Err(malformed_image("PLTE chunk must precede tRNS"));
                }
                if header.color_type == 0 || header.color_type == 4 {
                    return Err(malformed_image("PLTE chunk is invalid for grayscale PNG"));
                }
                if chunk.data.is_empty()
                    || chunk.data.len() > 256 * 3
                    || !chunk.data.len().is_multiple_of(3)
                {
                    return Err(malformed_image(
                        "PLTE chunk length is not a valid palette size",
                    ));
                }
                palette = chunk
                    .data
                    .chunks_exact(3)
                    .map(|rgb| [rgb[0], rgb[1], rgb[2]])
                    .collect();
                seen_plte = true;
            }
            b"tRNS" => {
                if seen_trns {
                    return Err(malformed_image("duplicate tRNS chunk"));
                }
                transparency = match header.color_type {
                    0 => {
                        if chunk.data.len() != 2 {
                            return Err(malformed_image("grayscale tRNS chunk must be 2 bytes"));
                        }
                        Transparency::GrayKey(u16::from_be_bytes([chunk.data[0], chunk.data[1]]))
                    }
                    2 => {
                        if chunk.data.len() != 6 {
                            return Err(malformed_image("RGB tRNS chunk must be 6 bytes"));
                        }
                        Transparency::RgbKey([
                            u16::from_be_bytes([chunk.data[0], chunk.data[1]]),
                            u16::from_be_bytes([chunk.data[2], chunk.data[3]]),
                            u16::from_be_bytes([chunk.data[4], chunk.data[5]]),
                        ])
                    }
                    3 => {
                        if !seen_plte || chunk.data.len() > palette.len() {
                            return Err(malformed_image("tRNS chunk does not match palette"));
                        }
                        Transparency::Palette(chunk.data)
                    }
                    _ => {
                        return Err(malformed_image(
                            "tRNS chunk is invalid for PNG with alpha channel",
                        ));
                    }
                };
                seen_trns = true;
            }
            b"IDAT" => break chunk,
            b"IEND" => return Err(malformed_image("PNG has no IDAT chunk")),
            _ => {}
        }
    };

    if header.color_type == 3 && palette.is_empty() {
        return Err(malformed_image("indexed PNG has no palette"));
    }

    let height = usize::try_from(header.height).map_err(|_| png_limit())?;
    let idat_reader = IdatChainReader::new(bytes, first_idat)?;
    let mut decoder = flate2::read::ZlibDecoder::new(idat_reader);
    let mut previous = vec![0_u8; header.row_bytes];
    let mut current = vec![0_u8; header.row_bytes];
    let mut filter = [0_u8; 1];
    let mut rgba = Vec::new();

    for row in 0..height {
        if let Err(error) = decoder.read_exact(&mut filter) {
            return Err(decoder_error(decoder.get_mut(), &error));
        }
        if let Err(error) = decoder.read_exact(&mut current) {
            return Err(decoder_error(decoder.get_mut(), &error));
        }
        unfilter_row(filter[0], &mut current, &previous, header.channels)?;
        expand_row(
            &current,
            header.color_type,
            header.channels,
            &palette,
            transparency,
            &mut rgba,
        )?;
        if row == 0 && height > 1 {
            let remaining = header
                .rgba_bytes
                .checked_sub(header.rgba_row_bytes)
                .ok_or_else(png_limit)?;
            rgba.try_reserve_exact(remaining)
                .map_err(|_| image_limit("PNG decoded bytes", header.rgba_bytes as u64))?;
        }
        std::mem::swap(&mut previous, &mut current);
    }

    let mut extra = [0_u8; 1];
    match decoder.read(&mut extra) {
        Ok(0) => {}
        Ok(_) => {
            return Err(malformed_image(
                "PNG image data exceeds the declared dimensions",
            ));
        }
        Err(error) => return Err(decoder_error(decoder.get_mut(), &error)),
    }
    let consumed = decoder.total_in();
    decoder.into_inner().finish_chunks(consumed)?;

    Ok(DecodedImage {
        width: header.width,
        height: header.height,
        rgba,
    })
}

fn decoder_error(reader: &mut IdatChainReader<'_>, error: &std::io::Error) -> DocsightError {
    reader
        .error
        .take()
        .unwrap_or_else(|| malformed_image(format!("PNG image data is not valid zlib: {error}")))
}

fn unfilter_row(
    filter: u8,
    row: &mut [u8],
    previous: &[u8],
    channels: usize,
) -> Result<(), DocsightError> {
    match filter {
        0 => {}
        1 => {
            for index in channels..row.len() {
                row[index] = row[index].wrapping_add(row[index - channels]);
            }
        }
        2 => {
            for index in 0..row.len() {
                row[index] = row[index].wrapping_add(previous[index]);
            }
        }
        3 => {
            for index in 0..row.len() {
                let left = if index >= channels {
                    u16::from(row[index - channels])
                } else {
                    0
                };
                let above = u16::from(previous[index]);
                row[index] = row[index].wrapping_add(((left + above) / 2) as u8);
            }
        }
        4 => {
            for index in 0..row.len() {
                let left = if index >= channels {
                    row[index - channels]
                } else {
                    0
                };
                let above = previous[index];
                let upper_left = if index >= channels {
                    previous[index - channels]
                } else {
                    0
                };
                row[index] = row[index].wrapping_add(paeth(left, above, upper_left));
            }
        }
        other => {
            return Err(malformed_image(format!("unknown PNG row filter {other}")));
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Transparency<'a> {
    None,
    Palette(&'a [u8]),
    GrayKey(u16),
    RgbKey([u16; 3]),
}

fn expand_row(
    row: &[u8],
    color_type: u8,
    channels: usize,
    palette: &[[u8; 3]],
    transparency: Transparency<'_>,
    rgba: &mut Vec<u8>,
) -> Result<(), DocsightError> {
    for pixel in row.chunks_exact(channels) {
        match color_type {
            0 => {
                let alpha = if matches!(
                    transparency,
                    Transparency::GrayKey(key) if u16::from(pixel[0]) == key
                ) {
                    0
                } else {
                    255
                };
                rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], alpha]);
            }
            2 => {
                let alpha = if matches!(
                    transparency,
                    Transparency::RgbKey(keys)
                        if [u16::from(pixel[0]), u16::from(pixel[1]), u16::from(pixel[2])] == keys
                ) {
                    0
                } else {
                    255
                };
                rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], alpha]);
            }
            3 => {
                let index = usize::from(pixel[0]);
                let color = palette.get(index).ok_or_else(|| {
                    malformed_image("indexed PNG references a missing palette entry")
                })?;
                let alpha = match transparency {
                    Transparency::Palette(table) => table.get(index).copied().unwrap_or(255),
                    _ => 255,
                };
                rgba.extend_from_slice(&[color[0], color[1], color[2], alpha]);
            }
            4 => rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]]),
            6 => rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], pixel[3]]),
            other => {
                return Err(DocsightError::UnsupportedFeature {
                    feature: format!("PNG color type {other}"),
                });
            }
        }
    }
    Ok(())
}

fn malformed_image(message: impl Into<String>) -> DocsightError {
    DocsightError::MalformedDocument {
        message: format!("embedded PNG image is malformed: {}", message.into()),
    }
}

fn image_limit(resource: &str, limit: u64) -> DocsightError {
    DocsightError::ResourceLimit {
        resource: resource.to_owned(),
        limit,
    }
}

#[cfg(test)]
mod tests {
    use super::encode_png;

    fn decode_idat(png: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        if png.len() < 8 || &png[..8] != b"\x89PNG\r\n\x1a\n" {
            return Err("missing PNG signature".into());
        }
        let mut cursor = 8_usize;
        let mut idat = Vec::new();
        loop {
            let end = cursor.checked_add(8).ok_or("truncated PNG chunk header")?;
            if end > png.len() {
                return Err("truncated PNG chunk header".into());
            }
            let length = u32::from_be_bytes([
                png[cursor],
                png[cursor + 1],
                png[cursor + 2],
                png[cursor + 3],
            ]) as usize;
            let kind = &png[cursor + 4..cursor + 8];
            let data_end = cursor
                .checked_add(8 + length)
                .ok_or("truncated PNG chunk data")?;
            if data_end > png.len() {
                return Err("truncated PNG chunk data".into());
            }
            if kind == b"IDAT" {
                idat.extend_from_slice(&png[cursor + 8..data_end]);
            }
            if kind == b"IEND" {
                break;
            }
            cursor = data_end.checked_add(4).ok_or("truncated PNG chunk")?;
        }
        let mut decoder = flate2::read::ZlibDecoder::new(idat.as_slice());
        let mut raw = Vec::new();
        use std::io::Read as _;
        decoder.read_to_end(&mut raw)?;
        Ok(raw)
    }

    #[test]
    fn encodes_deterministic_lossless_rgb() -> Result<(), Box<dyn std::error::Error>> {
        let pixels: Vec<u8> = (0..48).map(|value| (value * 7) as u8).collect();
        let first = encode_png(4, 4, &pixels)?;
        let second = encode_png(4, 4, &pixels)?;
        assert_eq!(first, second);
        let raw = decode_idat(&first)?;
        assert_eq!(raw.len(), 4 * (1 + 4 * 3));
        let solid = vec![200_u8; 300];
        let encoded = encode_png(10, 10, &solid)?;
        assert!(encoded.len() < solid.len());
        Ok(())
    }

    #[test]
    fn decodes_its_own_encoded_output() -> Result<(), Box<dyn std::error::Error>> {
        let pixels: Vec<u8> = (0..48).map(|value| (value * 7) as u8).collect();
        let encoded = super::encode_png(4, 4, &pixels)?;
        let decoded = super::decode_png(&encoded)?;
        assert_eq!(decoded.width, 4);
        assert_eq!(decoded.height, 4);
        assert_eq!(decoded.rgba.len(), 4 * 4 * 4);
        for index in 0..16 {
            assert_eq!(decoded.rgba[index * 4], pixels[index * 3]);
            assert_eq!(decoded.rgba[index * 4 + 1], pixels[index * 3 + 1]);
            assert_eq!(decoded.rgba[index * 4 + 2], pixels[index * 3 + 2]);
            assert_eq!(decoded.rgba[index * 4 + 3], 255);
        }
        assert_eq!(
            decoded.pixel(0, 0),
            Some([pixels[0], pixels[1], pixels[2], 255])
        );
        assert_eq!(decoded.pixel(4, 0), None);
        Ok(())
    }

    #[test]
    fn rejects_malformed_and_unsupported_images() -> Result<(), Box<dyn std::error::Error>> {
        assert!(super::decode_png(b"not a png").is_err());
        let mut truncated = super::encode_png(2, 2, &[0_u8; 12])?;
        truncated.truncate(20);
        assert!(super::decode_png(&truncated).is_err());
        let mut interlaced = super::encode_png(2, 2, &[0_u8; 12])?;
        interlaced[8 + 8 + 12] = 1;
        assert!(matches!(
            super::decode_png(&interlaced),
            Err(crate::DocsightError::UnsupportedFeature { .. })
                | Err(crate::DocsightError::MalformedDocument { .. })
        ));
        Ok(())
    }

    #[test]
    fn rejects_mismatched_pixel_buffers() -> Result<(), Box<dyn std::error::Error>> {
        assert!(encode_png(2, 2, &[0_u8; 11]).is_err());
        assert!(encode_png(2, 2, &[0_u8; 13]).is_err());
        assert!(encode_png(2, 2, &[0_u8; 12]).is_ok());
        Ok(())
    }

    fn build_chunk(kind: &[u8; 4], data: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut out = Vec::new();
        super::append_chunk(&mut out, kind, data)?;
        Ok(out)
    }

    fn build_ihdr(width: u32, height: u32, bit_depth: u8, color_type: u8) -> [u8; 13] {
        let mut header = [0_u8; 13];
        header[0..4].copy_from_slice(&width.to_be_bytes());
        header[4..8].copy_from_slice(&height.to_be_bytes());
        header[8] = bit_depth;
        header[9] = color_type;
        header
    }

    fn build_png(chunks: &[(&[u8; 4], &[u8])]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut png = super::SIGNATURE.to_vec();
        for (kind, data) in chunks {
            png.extend_from_slice(&build_chunk(kind, data)?);
        }
        Ok(png)
    }

    fn build_split_idat_png(
        header: &[u8; 13],
        extras: &[(&[u8; 4], &[u8])],
        raw: &[u8],
        chunk_size: usize,
    ) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let compressed = super::deflate(raw)?;
        let mut png = super::SIGNATURE.to_vec();
        png.extend_from_slice(&build_chunk(b"IHDR", header)?);
        for (kind, data) in extras {
            png.extend_from_slice(&build_chunk(kind, data)?);
        }
        for piece in compressed.chunks(chunk_size) {
            png.extend_from_slice(&build_chunk(b"IDAT", piece)?);
        }
        png.extend_from_slice(&build_chunk(b"IEND", &[])?);
        Ok(png)
    }

    fn fixture_path(name: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/adversarial")
            .join(name)
    }

    fn filtered_rows(rows: &[Vec<u8>], filters: &[u8], channels: usize) -> Vec<u8> {
        let row_bytes = rows[0].len();
        let mut previous = vec![0_u8; row_bytes];
        let mut raw = Vec::new();
        for (row, &filter) in rows.iter().zip(filters.iter()) {
            raw.push(filter);
            for (index, &byte) in row.iter().enumerate() {
                let left = if index >= channels {
                    row[index - channels]
                } else {
                    0
                };
                let upper = previous[index];
                let upper_left = if index >= channels {
                    previous[index - channels]
                } else {
                    0
                };
                let predicted = match filter {
                    0 => 0,
                    1 => left,
                    2 => upper,
                    3 => ((u16::from(left) + u16::from(upper)) / 2) as u8,
                    _ => super::paeth(left, upper, upper_left),
                };
                raw.push(byte.wrapping_sub(predicted));
            }
            previous.copy_from_slice(row);
        }
        raw
    }

    #[test]
    fn rejects_idat_before_ihdr() -> Result<(), Box<dyn std::error::Error>> {
        let header = build_ihdr(1, 1, 8, 2);
        let compressed = super::deflate(&[0, 10, 20, 30])?;
        let png = build_png(&[(b"IDAT", &compressed), (b"IHDR", &header), (b"IEND", &[])])?;
        assert!(matches!(
            super::decode_png(&png),
            Err(crate::DocsightError::MalformedDocument { .. })
        ));
        Ok(())
    }

    #[test]
    fn rejects_oversized_ihdr_before_reading_idat_or_iend() -> Result<(), Box<dyn std::error::Error>>
    {
        let bytes = std::fs::read(fixture_path("png_oversized_ihdr_bomb.png"))?;
        assert!(matches!(
            super::decode_png(&bytes),
            Err(crate::DocsightError::ResourceLimit { .. })
        ));
        let truncated = &bytes[..bytes.len() - 12];
        assert!(matches!(
            super::decode_png(truncated),
            Err(crate::DocsightError::ResourceLimit { .. })
        ));
        Ok(())
    }

    #[test]
    fn rejects_decompression_bomb_and_invalid_stream_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let bomb = std::fs::read(fixture_path("png_idat_decompression_bomb.png"))?;
        assert!(matches!(
            super::decode_png(&bomb),
            Err(crate::DocsightError::MalformedDocument { .. })
        ));

        let header = build_ihdr(2, 2, 8, 2);
        let valid_raw = [0_u8; 2 * (1 + 2 * 3)];
        let mut with_trailing = super::deflate(&valid_raw)?;
        with_trailing.extend_from_slice(b"extra");
        let trailing_png = build_png(&[
            (b"IHDR", &header),
            (b"IDAT", &with_trailing),
            (b"IEND", &[]),
        ])?;
        assert!(matches!(
            super::decode_png(&trailing_png),
            Err(crate::DocsightError::MalformedDocument { .. })
        ));

        let compressed = super::deflate(&valid_raw)?;
        let truncated_idat = build_png(&[
            (b"IHDR", &header),
            (b"IDAT", &compressed[..compressed.len() - 2]),
            (b"IEND", &[]),
        ])?;
        assert!(matches!(
            super::decode_png(&truncated_idat),
            Err(crate::DocsightError::MalformedDocument { .. })
        ));

        let missing_iend = build_png(&[(b"IHDR", &header), (b"IDAT", &compressed)])?;
        assert!(matches!(
            super::decode_png(&missing_iend),
            Err(crate::DocsightError::MalformedDocument { .. })
        ));

        let non_consecutive = build_png(&[
            (b"IHDR", &header),
            (b"IDAT", &compressed[..compressed.len() / 2]),
            (b"tEXt", b"Title\0Sample"),
            (b"IDAT", &compressed[compressed.len() / 2..]),
            (b"IEND", &[]),
        ])?;
        assert!(matches!(
            super::decode_png(&non_consecutive),
            Err(crate::DocsightError::MalformedDocument { .. })
        ));

        let mut bad_crc = build_png(&[
            (b"IHDR", &header),
            (b"IDAT", &compressed),
            (b"tEXt", b"Title\0Sample"),
            (b"IEND", &[]),
        ])?;
        let crc_index = bad_crc.len() - 13;
        bad_crc[crc_index] ^= 0x01;
        assert!(matches!(
            super::decode_png(&bad_crc),
            Err(crate::DocsightError::MalformedDocument { .. })
        ));
        Ok(())
    }

    #[test]
    fn decodes_single_byte_idat_chunks_across_color_types_and_filters()
    -> Result<(), Box<dyn std::error::Error>> {
        let filters = [0, 1, 2, 3, 4];

        let gray_rows: Vec<Vec<u8>> = (0..5)
            .map(|y| (0..4).map(|x| (y * 31 + x * 17) as u8).collect())
            .collect();
        let gray_png = build_split_idat_png(
            &build_ihdr(4, 5, 8, 0),
            &[],
            &filtered_rows(&gray_rows, &filters, 1),
            1,
        )?;
        let gray = super::decode_png(&gray_png)?;
        for (y, row) in gray_rows.iter().enumerate() {
            for (x, &v) in row.iter().enumerate() {
                assert_eq!(gray.pixel(x as u32, y as u32), Some([v, v, v, 255]));
            }
        }

        let rgb_rows: Vec<Vec<u8>> = (0..5)
            .map(|y| (0..12).map(|x| (y * 29 + x * 13) as u8).collect())
            .collect();
        let rgb_png = build_split_idat_png(
            &build_ihdr(4, 5, 8, 2),
            &[],
            &filtered_rows(&rgb_rows, &filters, 3),
            1,
        )?;
        let rgb = super::decode_png(&rgb_png)?;
        for (y, row) in rgb_rows.iter().enumerate() {
            for x in 0..4 {
                assert_eq!(
                    rgb.pixel(x as u32, y as u32),
                    Some([row[x * 3], row[x * 3 + 1], row[x * 3 + 2], 255])
                );
            }
        }

        let palette = [10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120];
        let trns = [12, 200];
        let idx_rows: Vec<Vec<u8>> = (0..5)
            .map(|y| (0..4).map(|x| ((x + y) % 4) as u8).collect())
            .collect();
        let idx_png = build_split_idat_png(
            &build_ihdr(4, 5, 8, 3),
            &[(b"PLTE", &palette), (b"tRNS", &trns)],
            &filtered_rows(&idx_rows, &filters, 1),
            1,
        )?;
        let idx = super::decode_png(&idx_png)?;
        for (y, row) in idx_rows.iter().enumerate() {
            for (x, &entry) in row.iter().enumerate() {
                let p = usize::from(entry);
                let alpha = trns.get(p).copied().unwrap_or(255);
                assert_eq!(
                    idx.pixel(x as u32, y as u32),
                    Some([
                        palette[p * 3],
                        palette[p * 3 + 1],
                        palette[p * 3 + 2],
                        alpha
                    ])
                );
            }
        }

        let ga_rows: Vec<Vec<u8>> = (0..5)
            .map(|y| (0..8).map(|x| (y * 23 + x * 19) as u8).collect())
            .collect();
        let ga_png = build_split_idat_png(
            &build_ihdr(4, 5, 8, 4),
            &[],
            &filtered_rows(&ga_rows, &filters, 2),
            1,
        )?;
        let ga = super::decode_png(&ga_png)?;
        for (y, row) in ga_rows.iter().enumerate() {
            for x in 0..4 {
                assert_eq!(
                    ga.pixel(x as u32, y as u32),
                    Some([row[x * 2], row[x * 2], row[x * 2], row[x * 2 + 1]])
                );
            }
        }

        let rgba_rows: Vec<Vec<u8>> = (0..5)
            .map(|y| (0..16).map(|x| (y * 37 + x * 11) as u8).collect())
            .collect();
        let rgba_png = build_split_idat_png(
            &build_ihdr(4, 5, 8, 6),
            &[],
            &filtered_rows(&rgba_rows, &filters, 4),
            1,
        )?;
        let rgba = super::decode_png(&rgba_png)?;
        for (y, row) in rgba_rows.iter().enumerate() {
            for x in 0..4 {
                assert_eq!(
                    rgba.pixel(x as u32, y as u32),
                    Some([row[x * 4], row[x * 4 + 1], row[x * 4 + 2], row[x * 4 + 3]])
                );
            }
        }

        for bit_depth in [1_u8, 2, 4, 16] {
            let unsupported = build_png(&[
                (b"IHDR", &build_ihdr(1, 1, bit_depth, 0)),
                (b"IDAT", &super::deflate(&[0, 0])?),
                (b"IEND", &[]),
            ])?;
            assert!(matches!(
                super::decode_png(&unsupported),
                Err(crate::DocsightError::UnsupportedFeature { .. })
            ));
        }

        let bad_color = build_png(&[
            (b"IHDR", &build_ihdr(1, 1, 8, 5)),
            (b"IDAT", &super::deflate(&[0, 0])?),
            (b"IEND", &[]),
        ])?;
        assert!(matches!(
            super::decode_png(&bad_color),
            Err(crate::DocsightError::UnsupportedFeature { .. })
        ));
        Ok(())
    }

    #[test]
    fn validates_and_applies_color_key_trns_for_grayscale_and_rgb()
    -> Result<(), Box<dyn std::error::Error>> {
        let gray_raw = [0, 5, 42, 200];
        let gray_png = build_split_idat_png(
            &build_ihdr(3, 1, 8, 0),
            &[(b"tRNS", &42_u16.to_be_bytes())],
            &gray_raw,
            64,
        )?;
        let gray = super::decode_png(&gray_png)?;
        assert_eq!(gray.pixel(0, 0), Some([5, 5, 5, 255]));
        assert_eq!(gray.pixel(1, 0), Some([42, 42, 42, 0]));
        assert_eq!(gray.pixel(2, 0), Some([200, 200, 200, 255]));

        let gray_high_byte_png = build_split_idat_png(
            &build_ihdr(1, 1, 8, 0),
            &[(b"tRNS", &0x0105_u16.to_be_bytes())],
            &[0, 5],
            64,
        )?;
        let gray_high_byte = super::decode_png(&gray_high_byte_png)?;
        assert_eq!(gray_high_byte.pixel(0, 0), Some([5, 5, 5, 255]));

        for bad in [&[][..], &[0], &[0, 42, 0]] {
            let png =
                build_split_idat_png(&build_ihdr(1, 1, 8, 0), &[(b"tRNS", bad)], &[0, 42], 64)?;
            assert!(matches!(
                super::decode_png(&png),
                Err(crate::DocsightError::MalformedDocument { .. })
            ));
        }

        let rgb_key = [0, 10, 0, 20, 0, 30];
        let rgb_raw = [0, 10, 20, 30, 10, 20, 31, 0, 0, 0];
        let rgb_png = build_split_idat_png(
            &build_ihdr(3, 1, 8, 2),
            &[(b"tRNS", &rgb_key)],
            &rgb_raw,
            64,
        )?;
        let rgb = super::decode_png(&rgb_png)?;
        assert_eq!(rgb.pixel(0, 0), Some([10, 20, 30, 0]));
        assert_eq!(rgb.pixel(1, 0), Some([10, 20, 31, 255]));
        assert_eq!(rgb.pixel(2, 0), Some([0, 0, 0, 255]));

        let rgb_high_byte_key = [1, 10, 0, 20, 0, 30];
        let rgb_high_byte_png = build_split_idat_png(
            &build_ihdr(1, 1, 8, 2),
            &[(b"tRNS", &rgb_high_byte_key)],
            &[0, 10, 20, 30],
            64,
        )?;
        let rgb_high_byte = super::decode_png(&rgb_high_byte_png)?;
        assert_eq!(rgb_high_byte.pixel(0, 0), Some([10, 20, 30, 255]));

        for bad in [
            &[][..],
            &[0, 10],
            &[0, 10, 0, 20, 0],
            &[0, 10, 0, 20, 0, 30, 0],
        ] {
            let png = build_split_idat_png(
                &build_ihdr(1, 1, 8, 2),
                &[(b"tRNS", bad)],
                &[0, 10, 20, 30],
                64,
            )?;
            assert!(matches!(
                super::decode_png(&png),
                Err(crate::DocsightError::MalformedDocument { .. })
            ));
        }
        Ok(())
    }

    #[test]
    fn round_trips_tiny_gradient_opaque_wide_and_alpha_pngs_with_streaming_crc()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(super::chunk_crc32(b"1234", b"56789"), 0xcbf4_3926);

        let cases: Vec<(u32, u32, Vec<u8>)> = vec![
            (1, 1, vec![12, 34, 56]),
            (8, 8, vec![255; 8 * 8 * 3]),
            (
                64,
                32,
                (0..32_u32)
                    .flat_map(|y| {
                        (0..64_u32)
                            .flat_map(move |x| [(x * 4) as u8, (y * 8) as u8, ((x + y) * 3) as u8])
                    })
                    .collect(),
            ),
            (
                1024,
                3,
                (0..1024_u32 * 3)
                    .flat_map(|i| {
                        [
                            (i % 251) as u8,
                            ((i * 7) % 256) as u8,
                            ((i * 13) % 256) as u8,
                        ]
                    })
                    .collect(),
            ),
        ];
        for (width, height, pixels) in cases {
            let encoded = encode_png(width, height, &pixels)?;
            let decoded = super::decode_png(&encoded)?;
            assert_eq!(decoded.width, width);
            assert_eq!(decoded.height, height);
            for y in 0..height {
                for x in 0..width {
                    let index = (y * width + x) as usize * 3;
                    assert_eq!(
                        decoded.pixel(x, y),
                        Some([pixels[index], pixels[index + 1], pixels[index + 2], 255])
                    );
                }
            }
        }

        let rgba_rows: Vec<Vec<u8>> = (0..6_u32)
            .map(|y| {
                (0..16_u32)
                    .flat_map(|x| [((x * 15) as u8), ((y * 40) as u8), 128, ((x * 17) as u8)])
                    .collect()
            })
            .collect();
        let filters = [0, 1, 2, 3, 4, 3];
        let rgba_png = build_split_idat_png(
            &build_ihdr(16, 6, 8, 6),
            &[],
            &filtered_rows(&rgba_rows, &filters, 4),
            19,
        )?;
        let decoded_rgba = super::decode_png(&rgba_png)?;
        for (y, row) in rgba_rows.iter().enumerate() {
            for x in 0..16 {
                assert_eq!(
                    decoded_rgba.pixel(x as u32, y as u32),
                    Some([row[x * 4], row[x * 4 + 1], row[x * 4 + 2], row[x * 4 + 3]])
                );
            }
        }
        Ok(())
    }
}
