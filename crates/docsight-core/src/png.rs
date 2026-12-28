use crate::DocsightError;
use std::io::{Cursor, Read, Write};

const SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const DEFLATE_LEVEL: u32 = 6;
const IDAT_CHUNK_BYTES: usize = 128 * 1024;
const DEFLATE_INPUT_BYTES: usize = 64 * 1024;
const SKIP_SCRATCH_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PngColorType {
    Rgb,
    Rgba,
}

impl PngColorType {
    fn channels(self) -> usize {
        match self {
            Self::Rgb => 3,
            Self::Rgba => 4,
        }
    }

    fn code(self) -> u8 {
        match self {
            Self::Rgb => 2,
            Self::Rgba => 6,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PngInfo {
    pub width: u32,
    pub height: u32,
    pub color_type: u8,
}

struct IdatChunkWriter<W: Write> {
    inner: W,
    buf: Vec<u8>,
}

impl<W: Write> IdatChunkWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            buf: Vec::new(),
        }
    }

    fn flush_chunk(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        write_chunk_io(&mut self.inner, b"IDAT", &self.buf)?;
        self.buf.clear();
        Ok(())
    }

    fn finish_idat(mut self) -> Result<W, DocsightError> {
        self.flush_chunk().map_err(png_write_error)?;
        Ok(self.inner)
    }
}

impl<W: Write> Write for IdatChunkWriter<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let mut remaining = data;
        while !remaining.is_empty() {
            let space = IDAT_CHUNK_BYTES.saturating_sub(self.buf.len());
            if space == 0 {
                self.flush_chunk()?;
                continue;
            }
            if self.buf.is_empty() && remaining.len() >= IDAT_CHUNK_BYTES {
                let take = IDAT_CHUNK_BYTES;
                write_chunk_io(&mut self.inner, b"IDAT", &remaining[..take])?;
                remaining = &remaining[take..];
                continue;
            }
            let take = remaining.len().min(space);
            if self.buf.capacity() == 0 {
                self.buf
                    .try_reserve(IDAT_CHUNK_BYTES.min(remaining.len().max(256)))
                    .map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::OutOfMemory,
                            "PNG IDAT buffer allocation failed",
                        )
                    })?;
            }
            self.buf.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if self.buf.len() == IDAT_CHUNK_BYTES {
                self.flush_chunk()?;
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

pub struct PngStreamWriter<W: Write> {
    height: u32,
    channels: usize,
    row_bytes: usize,
    rows_written: u32,
    previous: Vec<u8>,
    filtered: Vec<u8>,
    input_buf: Vec<u8>,
    encoder: flate2::write::ZlibEncoder<IdatChunkWriter<W>>,
}

impl<W: Write> PngStreamWriter<W> {
    pub fn new_rgb(writer: W, width: u32, height: u32) -> Result<Self, DocsightError> {
        Self::new(writer, width, height, PngColorType::Rgb)
    }

    pub fn new_rgba(writer: W, width: u32, height: u32) -> Result<Self, DocsightError> {
        Self::new(writer, width, height, PngColorType::Rgba)
    }

    pub fn new(
        mut writer: W,
        width: u32,
        height: u32,
        color_type: PngColorType,
    ) -> Result<Self, DocsightError> {
        if width == 0 || height == 0 {
            return Err(DocsightError::InvalidArgument {
                message: "PNG dimensions must be positive".to_owned(),
            });
        }
        let channels = color_type.channels();
        let pixel_width = usize::try_from(width).map_err(|_| png_limit())?;
        let row_bytes = pixel_width.checked_mul(channels).ok_or_else(png_limit)?;
        let filtered_len = row_bytes.checked_add(1).ok_or_else(png_limit)?;
        let mut previous = Vec::new();
        previous
            .try_reserve_exact(row_bytes)
            .map_err(|_| png_limit())?;
        previous.resize(row_bytes, 0);
        let mut filtered = Vec::new();
        filtered
            .try_reserve_exact(filtered_len)
            .map_err(|_| png_limit())?;
        let mut input_buf = Vec::new();
        input_buf
            .try_reserve_exact(DEFLATE_INPUT_BYTES)
            .map_err(|_| png_limit())?;
        writer.write_all(&SIGNATURE).map_err(png_write_error)?;
        let mut header = [0_u8; 13];
        header[0..4].copy_from_slice(&width.to_be_bytes());
        header[4..8].copy_from_slice(&height.to_be_bytes());
        header[8..13].copy_from_slice(&[8, color_type.code(), 0, 0, 0]);
        write_chunk_io(&mut writer, b"IHDR", &header).map_err(png_write_error)?;
        let encoder = flate2::write::ZlibEncoder::new(
            IdatChunkWriter::new(writer),
            flate2::Compression::new(DEFLATE_LEVEL),
        );
        Ok(Self {
            height,
            channels,
            row_bytes,
            rows_written: 0,
            previous,
            filtered,
            input_buf,
            encoder,
        })
    }

    pub fn write_row(&mut self, row: &[u8]) -> Result<(), DocsightError> {
        if self.rows_written >= self.height {
            return Err(DocsightError::InvalidArgument {
                message: "PNG received more rows than declared height".to_owned(),
            });
        }
        if row.len() != self.row_bytes {
            return Err(DocsightError::InvalidArgument {
                message: "PNG row buffer does not match declared width".to_owned(),
            });
        }
        let best = select_best_filter(row, &self.previous, self.channels);
        self.filtered.clear();
        self.filtered.push(best);
        filter_row(best, row, &self.previous, self.channels, &mut self.filtered);
        let mut remaining = self.filtered.as_slice();
        while !remaining.is_empty() {
            let space = DEFLATE_INPUT_BYTES.saturating_sub(self.input_buf.len());
            if space == 0 {
                self.encoder
                    .write_all(&self.input_buf)
                    .map_err(png_write_error)?;
                self.input_buf.clear();
                continue;
            }
            if self.input_buf.is_empty() && remaining.len() >= DEFLATE_INPUT_BYTES {
                self.encoder
                    .write_all(&remaining[..DEFLATE_INPUT_BYTES])
                    .map_err(png_write_error)?;
                remaining = &remaining[DEFLATE_INPUT_BYTES..];
                continue;
            }
            let take = remaining.len().min(space);
            self.input_buf.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if self.input_buf.len() == DEFLATE_INPUT_BYTES {
                self.encoder
                    .write_all(&self.input_buf)
                    .map_err(png_write_error)?;
                self.input_buf.clear();
            }
        }
        self.previous.copy_from_slice(row);
        self.rows_written += 1;
        Ok(())
    }

    pub fn finish(mut self) -> Result<W, DocsightError> {
        if self.rows_written != self.height {
            return Err(DocsightError::InvalidArgument {
                message: "PNG finished before all declared rows were written".to_owned(),
            });
        }
        if !self.input_buf.is_empty() {
            self.encoder
                .write_all(&self.input_buf)
                .map_err(png_write_error)?;
            self.input_buf.clear();
        }
        let idat_writer = self.encoder.finish().map_err(png_write_error)?;
        let mut writer = idat_writer.finish_idat()?;
        write_chunk_io(&mut writer, b"IEND", &[]).map_err(png_write_error)?;
        writer.flush().map_err(png_write_error)?;
        Ok(writer)
    }
}

pub fn encode_png_to<W: Write>(
    width: u32,
    height: u32,
    pixels: &[u8],
    writer: W,
) -> Result<W, DocsightError> {
    encode_png_color_to(width, height, pixels, PngColorType::Rgb, writer)
}

pub fn encode_png_rgba_to<W: Write>(
    width: u32,
    height: u32,
    pixels: &[u8],
    writer: W,
) -> Result<W, DocsightError> {
    encode_png_color_to(width, height, pixels, PngColorType::Rgba, writer)
}

fn encode_png_color_to<W: Write>(
    width: u32,
    height: u32,
    pixels: &[u8],
    color_type: PngColorType,
    writer: W,
) -> Result<W, DocsightError> {
    let channels = color_type.channels();
    let pixel_width = usize::try_from(width).map_err(|_| png_limit())?;
    let row_bytes = pixel_width.checked_mul(channels).ok_or_else(png_limit)?;
    let expected = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(png_limit)?;
    if pixels.len() != expected {
        return Err(DocsightError::InvalidArgument {
            message: "PNG pixel buffer does not match the declared dimensions".to_owned(),
        });
    }
    let mut stream = PngStreamWriter::new(writer, width, height, color_type)?;
    for row in pixels.chunks_exact(row_bytes) {
        stream.write_row(row)?;
    }
    stream.finish()
}

pub fn encode_png(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, DocsightError> {
    encode_png_to(width, height, pixels, Vec::new())
}

fn select_best_filter(row: &[u8], previous: &[u8], channels: usize) -> u8 {
    let mut scores = [0_u64; 5];
    let head = channels.min(row.len());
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
        let left = row[index - channels];
        let upper = previous[index];
        let upper_left = previous[index - channels];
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

fn filter_row(filter: u8, row: &[u8], previous: &[u8], channels: usize, output: &mut Vec<u8>) {
    let head = channels.min(row.len());
    match filter {
        1 => {
            output.extend_from_slice(&row[..head]);
            for index in head..row.len() {
                output.push(row[index].wrapping_sub(row[index - channels]));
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
                let left = row[index - channels];
                let average = ((u16::from(left) + u16::from(previous[index])) / 2) as u8;
                output.push(row[index].wrapping_sub(average));
            }
        }
        4 => {
            for index in 0..head {
                output.push(row[index].wrapping_sub(paeth(0, previous[index], 0)));
            }
            for index in head..row.len() {
                let left = row[index - channels];
                let upper = previous[index];
                let upper_left = previous[index - channels];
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

#[cfg(test)]
fn deflate(bytes: &[u8]) -> Result<Vec<u8>, DocsightError> {
    let mut encoder =
        flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(DEFLATE_LEVEL));
    encoder
        .write_all(bytes)
        .and_then(|()| encoder.finish())
        .map_err(png_write_error)
}

fn png_write_error(error: std::io::Error) -> DocsightError {
    DocsightError::BackendFailure {
        backend: "deflate".to_owned(),
        message: error.to_string(),
    }
}

fn write_chunk_io<W: Write>(output: &mut W, kind: &[u8; 4], data: &[u8]) -> std::io::Result<()> {
    let length = u32::try_from(data.len()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "PNG chunk exceeds u32 byte length",
        )
    })?;
    output.write_all(&length.to_be_bytes())?;
    output.write_all(kind)?;
    output.write_all(data)?;
    output.write_all(&chunk_crc32(kind, data).to_be_bytes())
}

#[cfg(test)]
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
    bit_depth: u8,
    color_type: u8,
    interlace: u8,
    channels: usize,
    filter_bpp: usize,
    row_bytes: usize,
    rgba_row_bytes: usize,
}

const ADAM7_PASSES: [(u32, u32, u32, u32); 7] = [
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
];

fn png_row_bytes(width: u32, channels: usize, bit_depth: u8) -> Result<usize, DocsightError> {
    let bits_per_pixel = u64::try_from(channels)
        .ok()
        .and_then(|c| c.checked_mul(u64::from(bit_depth)))
        .ok_or_else(png_limit)?;
    let row_bits = u64::from(width)
        .checked_mul(bits_per_pixel)
        .ok_or_else(png_limit)?;
    usize::try_from(row_bits.div_ceil(8)).map_err(|_| png_limit())
}

fn adam7_pass_dimensions(width: u32, height: u32, pass: (u32, u32, u32, u32)) -> (u32, u32) {
    let (x_start, y_start, x_step, y_step) = pass;
    let pass_w = if width > x_start {
        (width - x_start).div_ceil(x_step)
    } else {
        0
    };
    let pass_h = if height > y_start {
        (height - y_start).div_ceil(y_step)
    } else {
        0
    };
    (pass_w, pass_h)
}

fn read_exact_retry<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<()> {
    let mut offset = 0_usize;
    while offset < buf.len() {
        match reader.read(&mut buf[offset..]) {
            Ok(0) => return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)),
            Ok(read) => offset += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

struct StreamChunkHeader {
    length: u32,
    kind: [u8; 4],
}

fn read_chunk_header<R: Read>(reader: &mut R) -> Result<Option<StreamChunkHeader>, DocsightError> {
    let mut header = [0_u8; 8];
    let mut filled = 0_usize;
    while filled < header.len() {
        match reader.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(malformed_image("truncated PNG chunk header")),
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(malformed_image(format!(
                    "failed to read PNG chunk header: {error}"
                )));
            }
        }
    }
    let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let _ =
        usize::try_from(length).map_err(|_| malformed_image("chunk length overflows the image"))?;
    let kind = [header[4], header[5], header[6], header[7]];
    Ok(Some(StreamChunkHeader { length, kind }))
}

fn read_expected_crc<R: Read>(
    reader: &mut R,
    hasher: crc32fast::Hasher,
) -> Result<(), DocsightError> {
    let mut crc_bytes = [0_u8; 4];
    read_exact_retry(reader, &mut crc_bytes)
        .map_err(|_| malformed_image("truncated PNG chunk data"))?;
    let expected = u32::from_be_bytes(crc_bytes);
    if hasher.finalize() != expected {
        return Err(malformed_image("PNG chunk CRC mismatch"));
    }
    Ok(())
}

fn read_bounded_chunk_data<R: Read>(
    reader: &mut R,
    header: &StreamChunkHeader,
    max_len: usize,
) -> Result<Vec<u8>, DocsightError> {
    let len = usize::try_from(header.length)
        .map_err(|_| malformed_image("chunk length overflows the image"))?;
    if len > max_len {
        return Err(malformed_image("PNG metadata chunk exceeds valid size"));
    }
    let mut data = vec![0_u8; len];
    read_exact_retry(reader, &mut data).map_err(|_| malformed_image("truncated PNG chunk data"))?;
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&header.kind);
    hasher.update(&data);
    read_expected_crc(reader, hasher)?;
    Ok(data)
}

fn skip_chunk_data<R: Read>(
    reader: &mut R,
    header: &StreamChunkHeader,
) -> Result<(), DocsightError> {
    let mut remaining = header.length;
    let mut scratch = [0_u8; SKIP_SCRATCH_BYTES];
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&header.kind);
    while remaining > 0 {
        let want = (remaining as usize).min(scratch.len());
        let read = match reader.read(&mut scratch[..want]) {
            Ok(0) => return Err(malformed_image("truncated PNG chunk data")),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(malformed_image("truncated PNG chunk data")),
        };
        hasher.update(&scratch[..read]);
        remaining -= read as u32;
    }
    read_expected_crc(reader, hasher)
}

fn parse_ihdr_data(
    kind: &[u8; 4],
    data: &[u8],
    max_pixels: Option<u64>,
    max_raw_bytes: Option<u64>,
) -> Result<ImageHeader, DocsightError> {
    if kind != b"IHDR" {
        return Err(malformed_image("PNG must start with an IHDR chunk"));
    }
    if data.len() != 13 {
        return Err(malformed_image("IHDR chunk has an invalid length"));
    }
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
    let total_pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(png_limit)?;
    if let Some(limit) = max_pixels
        && total_pixels > limit
    {
        return Err(image_limit("PNG pixels", limit));
    }
    if compression != 0 {
        return Err(malformed_image("unsupported PNG compression method"));
    }
    if filter != 0 {
        return Err(malformed_image("unsupported PNG filter method"));
    }
    if interlace > 1 {
        return Err(malformed_image(format!(
            "unsupported PNG interlace method {interlace}"
        )));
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
    let valid_depth = match color_type {
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        2 | 4 | 6 => matches!(bit_depth, 8 | 16),
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        _ => false,
    };
    if !valid_depth {
        return Err(malformed_image(format!(
            "invalid PNG bit depth {bit_depth} for color type {color_type}"
        )));
    }
    let width_usize = usize::try_from(width).map_err(|_| png_limit())?;
    let height_usize = usize::try_from(height).map_err(|_| png_limit())?;
    let filter_bpp = (channels * usize::from(bit_depth)).div_ceil(8);
    let row_bytes = png_row_bytes(width, channels, bit_depth)?;
    let expected_raw_bytes = if interlace == 0 {
        u64::try_from(row_bytes)
            .ok()
            .and_then(|value| value.checked_add(1))
            .and_then(|stride| stride.checked_mul(u64::from(height)))
            .ok_or_else(png_limit)?
    } else {
        let mut total = 0_u64;
        for pass in ADAM7_PASSES {
            let (pass_w, pass_h) = adam7_pass_dimensions(width, height, pass);
            if pass_w == 0 || pass_h == 0 {
                continue;
            }
            let pass_row = png_row_bytes(pass_w, channels, bit_depth)?;
            let pass_bytes = u64::try_from(pass_row)
                .ok()
                .and_then(|value| value.checked_add(1))
                .and_then(|stride| stride.checked_mul(u64::from(pass_h)))
                .ok_or_else(png_limit)?;
            total = total.checked_add(pass_bytes).ok_or_else(png_limit)?;
        }
        total
    };
    if let Some(limit) = max_raw_bytes
        && expected_raw_bytes > limit
    {
        return Err(image_limit("PNG decoded bytes", limit));
    }
    let rgba_row_bytes = width_usize.checked_mul(4).ok_or_else(png_limit)?;
    let _ = rgba_row_bytes
        .checked_mul(height_usize)
        .ok_or_else(png_limit)?;
    Ok(ImageHeader {
        width,
        height,
        bit_depth,
        color_type,
        interlace,
        channels,
        filter_bpp,
        row_bytes,
        rgba_row_bytes,
    })
}

struct IdatChainStreamReader<R: Read> {
    reader: R,
    remaining_in_chunk: u32,
    chunk_crc: crc32fast::Hasher,
    total_idat_bytes: u64,
    max_compressed_bytes: Option<u64>,
    idat_done: bool,
    ended: bool,
    error: Option<DocsightError>,
}

impl<R: Read> IdatChainStreamReader<R> {
    fn new(
        reader: R,
        first_idat: StreamChunkHeader,
        max_compressed_bytes: Option<u64>,
    ) -> Result<Self, DocsightError> {
        let initial_bytes = u64::from(first_idat.length);
        if let Some(limit) = max_compressed_bytes
            && initial_bytes > limit
        {
            return Err(image_limit("PNG compressed bytes", limit));
        }
        let mut chunk_crc = crc32fast::Hasher::new();
        chunk_crc.update(&first_idat.kind);
        Ok(Self {
            reader,
            remaining_in_chunk: first_idat.length,
            chunk_crc,
            total_idat_bytes: initial_bytes,
            max_compressed_bytes,
            idat_done: false,
            ended: false,
            error: None,
        })
    }

    fn add_idat_bytes(&mut self, len: u32) -> Result<(), DocsightError> {
        let next = self
            .total_idat_bytes
            .checked_add(u64::from(len))
            .ok_or_else(png_limit)?;
        if let Some(limit) = self.max_compressed_bytes
            && next > limit
        {
            return Err(image_limit("PNG compressed bytes", limit));
        }
        self.total_idat_bytes = next;
        Ok(())
    }

    fn drain_current_chunk(&mut self) -> Result<(), DocsightError> {
        let mut scratch = [0_u8; SKIP_SCRATCH_BYTES];
        while self.remaining_in_chunk > 0 {
            let want = (self.remaining_in_chunk as usize).min(scratch.len());
            let read = match self.reader.read(&mut scratch[..want]) {
                Ok(0) => return Err(malformed_image("truncated PNG chunk data")),
                Ok(read) => read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(malformed_image("truncated PNG chunk data")),
            };
            self.chunk_crc.update(&scratch[..read]);
            self.remaining_in_chunk -= read as u32;
        }
        let hasher = std::mem::take(&mut self.chunk_crc);
        read_expected_crc(&mut self.reader, hasher)
    }

    fn finish_chunks(mut self, consumed_zlib_bytes: u64) -> Result<(), DocsightError> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        if !self.idat_done && !self.ended {
            self.drain_current_chunk()?;
        }
        while !self.ended {
            let header = read_chunk_header(&mut self.reader)?
                .ok_or_else(|| malformed_image("PNG has no IEND chunk"))?;
            match &header.kind {
                b"IDAT" => {
                    if self.idat_done {
                        return Err(malformed_image("IDAT chunks are not consecutive"));
                    }
                    self.add_idat_bytes(header.length)?;
                    skip_chunk_data(&mut self.reader, &header)?;
                }
                b"IEND" => {
                    if header.length != 0 {
                        return Err(malformed_image("IEND chunk must be empty"));
                    }
                    let mut hasher = crc32fast::Hasher::new();
                    hasher.update(&header.kind);
                    read_expected_crc(&mut self.reader, hasher)?;
                    self.ended = true;
                }
                b"IHDR" | b"PLTE" | b"tRNS" => {
                    return Err(malformed_image("unexpected chunk after IDAT"));
                }
                _ => {
                    skip_chunk_data(&mut self.reader, &header)?;
                    self.idat_done = true;
                }
            }
        }
        if consumed_zlib_bytes != self.total_idat_bytes {
            return Err(malformed_image(
                "PNG image data contains trailing unconsumed bytes",
            ));
        }
        Ok(())
    }
}

impl<R: Read> Read for IdatChainStreamReader<R> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while self.remaining_in_chunk == 0 {
            if self.idat_done || self.ended {
                return Ok(0);
            }
            let hasher = std::mem::take(&mut self.chunk_crc);
            if let Err(error) = read_expected_crc(&mut self.reader, hasher) {
                self.error = Some(error);
                return Err(std::io::Error::other("invalid PNG IDAT chunk CRC"));
            }
            let header = match read_chunk_header(&mut self.reader) {
                Ok(Some(header)) => header,
                Ok(None) => {
                    self.error = Some(malformed_image("PNG has no IEND chunk"));
                    return Err(std::io::Error::other("missing PNG IEND chunk"));
                }
                Err(error) => {
                    self.error = Some(error);
                    return Err(std::io::Error::other("invalid PNG chunk"));
                }
            };
            match &header.kind {
                b"IDAT" => {
                    if let Err(error) = self.add_idat_bytes(header.length) {
                        self.error = Some(error);
                        return Err(std::io::Error::other("PNG compressed bytes limit exceeded"));
                    }
                    self.chunk_crc = crc32fast::Hasher::new();
                    self.chunk_crc.update(&header.kind);
                    self.remaining_in_chunk = header.length;
                }
                b"IEND" => {
                    if header.length != 0 {
                        self.error = Some(malformed_image("IEND chunk must be empty"));
                        return Err(std::io::Error::other("invalid PNG IEND chunk"));
                    }
                    let mut iend_hasher = crc32fast::Hasher::new();
                    iend_hasher.update(&header.kind);
                    if let Err(error) = read_expected_crc(&mut self.reader, iend_hasher) {
                        self.error = Some(error);
                        return Err(std::io::Error::other("invalid PNG IEND chunk CRC"));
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
                    if let Err(error) = skip_chunk_data(&mut self.reader, &header) {
                        self.error = Some(error);
                        return Err(std::io::Error::other("invalid PNG ancillary chunk"));
                    }
                    self.idat_done = true;
                    return Ok(0);
                }
            }
        }
        let want = output.len().min(self.remaining_in_chunk as usize);
        loop {
            match self.reader.read(&mut output[..want]) {
                Ok(0) => {
                    self.error = Some(malformed_image("truncated PNG chunk data"));
                    return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
                }
                Ok(read) => {
                    self.chunk_crc.update(&output[..read]);
                    self.remaining_in_chunk -= read as u32;
                    return Ok(read);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

pub fn decode_png_rows<R: Read, F>(reader: R, on_row: F) -> Result<PngInfo, DocsightError>
where
    F: FnMut(u32, &[u8]) -> Result<(), DocsightError>,
{
    decode_png_rows_with_limits(reader, None, None, on_row)
}

pub fn decode_png_rows_with_limits<R: Read, F>(
    reader: R,
    max_pixels: Option<u64>,
    max_raw_bytes: Option<u64>,
    on_row: F,
) -> Result<PngInfo, DocsightError>
where
    F: FnMut(u32, &[u8]) -> Result<(), DocsightError>,
{
    decode_png_rows_impl(reader, max_pixels, max_raw_bytes, |_| Ok(()), on_row)
}

enum PngOutput<'a, F> {
    Rows(&'a mut F),
    Buffer(&'a mut Vec<u8>),
}

fn decode_png_rows_impl<R: Read, H, F>(
    reader: R,
    max_pixels: Option<u64>,
    max_raw_bytes: Option<u64>,
    on_header: H,
    mut on_row: F,
) -> Result<PngInfo, DocsightError>
where
    H: FnOnce(&PngInfo) -> Result<(), DocsightError>,
    F: FnMut(u32, &[u8]) -> Result<(), DocsightError>,
{
    decode_png_output_impl(
        reader,
        max_pixels,
        max_raw_bytes,
        on_header,
        PngOutput::Rows(&mut on_row),
    )
}

fn decode_png_output_impl<R: Read, H, F>(
    mut reader: R,
    max_pixels: Option<u64>,
    max_raw_bytes: Option<u64>,
    on_header: H,
    mut output: PngOutput<'_, F>,
) -> Result<PngInfo, DocsightError>
where
    H: FnOnce(&PngInfo) -> Result<(), DocsightError>,
    F: FnMut(u32, &[u8]) -> Result<(), DocsightError>,
{
    let mut signature = [0_u8; 8];
    read_exact_retry(&mut reader, &mut signature)
        .map_err(|_| malformed_image("data does not start with a PNG signature"))?;
    if signature != SIGNATURE {
        return Err(malformed_image("data does not start with a PNG signature"));
    }
    let first_header = read_chunk_header(&mut reader)?
        .ok_or_else(|| malformed_image("truncated PNG chunk header"))?;
    if &first_header.kind != b"IHDR" {
        return Err(malformed_image("PNG must start with an IHDR chunk"));
    }
    let ihdr_data = read_bounded_chunk_data(&mut reader, &first_header, 13)?;
    let header = parse_ihdr_data(&first_header.kind, &ihdr_data, max_pixels, max_raw_bytes)?;

    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut transparency_bytes: Vec<u8> = Vec::new();
    let mut transparency_kind = TransparencyKind::None;
    let mut seen_plte = false;
    let mut seen_trns = false;
    let first_idat = loop {
        let chunk = read_chunk_header(&mut reader)?
            .ok_or_else(|| malformed_image("PNG has no IDAT chunk"))?;
        match &chunk.kind {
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
                let data = read_bounded_chunk_data(&mut reader, &chunk, 256 * 3)?;
                if data.is_empty() || !data.len().is_multiple_of(3) {
                    return Err(malformed_image(
                        "PLTE chunk length is not a valid palette size",
                    ));
                }
                palette = data
                    .chunks_exact(3)
                    .map(|rgb| [rgb[0], rgb[1], rgb[2]])
                    .collect();
                seen_plte = true;
            }
            b"tRNS" => {
                if seen_trns {
                    return Err(malformed_image("duplicate tRNS chunk"));
                }
                match header.color_type {
                    0 => {
                        let data = read_bounded_chunk_data(&mut reader, &chunk, 2)?;
                        if data.len() != 2 {
                            return Err(malformed_image("grayscale tRNS chunk must be 2 bytes"));
                        }
                        transparency_kind =
                            TransparencyKind::GrayKey(u16::from_be_bytes([data[0], data[1]]));
                    }
                    2 => {
                        let data = read_bounded_chunk_data(&mut reader, &chunk, 6)?;
                        if data.len() != 6 {
                            return Err(malformed_image("RGB tRNS chunk must be 6 bytes"));
                        }
                        transparency_kind = TransparencyKind::RgbKey([
                            u16::from_be_bytes([data[0], data[1]]),
                            u16::from_be_bytes([data[2], data[3]]),
                            u16::from_be_bytes([data[4], data[5]]),
                        ]);
                    }
                    3 => {
                        let data = read_bounded_chunk_data(&mut reader, &chunk, palette.len())?;
                        if !seen_plte || data.len() > palette.len() {
                            return Err(malformed_image("tRNS chunk does not match palette"));
                        }
                        transparency_bytes = data;
                        transparency_kind = TransparencyKind::Palette;
                    }
                    _ => {
                        return Err(malformed_image(
                            "tRNS chunk is invalid for PNG with alpha channel",
                        ));
                    }
                }
                seen_trns = true;
            }
            b"IDAT" => break chunk,
            b"IEND" => return Err(malformed_image("PNG has no IDAT chunk")),
            _ => skip_chunk_data(&mut reader, &chunk)?,
        }
    };

    if header.color_type == 3 {
        if palette.is_empty() {
            return Err(malformed_image("indexed PNG has no palette"));
        }
        let max_entries = 1_usize << usize::from(header.bit_depth);
        if palette.len() > max_entries {
            return Err(malformed_image(
                "PLTE chunk has more entries than the indexed bit depth allows",
            ));
        }
    }

    let transparency = match transparency_kind {
        TransparencyKind::None => Transparency::None,
        TransparencyKind::Palette => Transparency::Palette(&transparency_bytes),
        TransparencyKind::GrayKey(key) => Transparency::GrayKey(key),
        TransparencyKind::RgbKey(keys) => Transparency::RgbKey(keys),
    };

    let info = PngInfo {
        width: header.width,
        height: header.height,
        color_type: header.color_type,
    };
    on_header(&info)?;
    let max_compressed_bytes =
        max_raw_bytes.map(|limit| limit.saturating_add((limit / 16_383).saturating_mul(5) + 64));
    let idat_reader = IdatChainStreamReader::new(reader, first_idat, max_compressed_bytes)?;
    let mut decoder = flate2::read::ZlibDecoder::new(idat_reader);
    let mut filter = [0_u8; 1];

    if header.interlace == 0 {
        let mut previous = Vec::new();
        previous
            .try_reserve_exact(header.row_bytes)
            .map_err(|_| image_limit("PNG row bytes", header.row_bytes as u64))?;
        previous.resize(header.row_bytes, 0);
        let mut current = Vec::new();
        current
            .try_reserve_exact(header.row_bytes)
            .map_err(|_| image_limit("PNG row bytes", header.row_bytes as u64))?;
        current.resize(header.row_bytes, 0);
        let mut rgba_row = Vec::new();
        rgba_row
            .try_reserve_exact(header.rgba_row_bytes)
            .map_err(|_| image_limit("PNG row bytes", header.rgba_row_bytes as u64))?;

        for row in 0..header.height {
            if let Err(error) = decoder.read_exact(&mut filter) {
                return Err(decoder_error(decoder.get_mut(), &error));
            }
            if let Err(error) = decoder.read_exact(&mut current) {
                return Err(decoder_error(decoder.get_mut(), &error));
            }
            unfilter_row(filter[0], &mut current, &previous, header.filter_bpp)?;
            rgba_row.clear();
            expand_row(
                &current,
                header.width,
                header.color_type,
                header.bit_depth,
                &palette,
                transparency,
                &mut rgba_row,
            )?;
            match &mut output {
                PngOutput::Rows(on_row) => on_row(row, &rgba_row)?,
                PngOutput::Buffer(full_rgba) => {
                    if row == 0 {
                        let total_rgba_bytes = header
                            .rgba_row_bytes
                            .checked_mul(usize::try_from(header.height).map_err(|_| png_limit())?)
                            .ok_or_else(png_limit)?;
                        full_rgba.try_reserve_exact(total_rgba_bytes).map_err(|_| {
                            image_limit("PNG decoded bytes", total_rgba_bytes as u64)
                        })?;
                    }
                    full_rgba.extend_from_slice(&rgba_row);
                }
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
    } else {
        let total_rgba_bytes = header
            .rgba_row_bytes
            .checked_mul(usize::try_from(header.height).map_err(|_| png_limit())?)
            .ok_or_else(png_limit)?;
        let mut owned_rgba = Vec::new();
        let full_rgba: &mut Vec<u8> = match &mut output {
            PngOutput::Buffer(target) => target,
            PngOutput::Rows(_) => &mut owned_rgba,
        };
        full_rgba
            .try_reserve_exact(total_rgba_bytes)
            .map_err(|_| image_limit("PNG decoded bytes", total_rgba_bytes as u64))?;
        full_rgba.resize(total_rgba_bytes, 0);

        let mut previous = Vec::new();
        previous
            .try_reserve_exact(header.row_bytes)
            .map_err(|_| image_limit("PNG row bytes", header.row_bytes as u64))?;
        let mut current = Vec::new();
        current
            .try_reserve_exact(header.row_bytes)
            .map_err(|_| image_limit("PNG row bytes", header.row_bytes as u64))?;
        let mut pass_rgba = Vec::new();
        pass_rgba
            .try_reserve_exact(header.rgba_row_bytes)
            .map_err(|_| image_limit("PNG row bytes", header.rgba_row_bytes as u64))?;

        for pass in ADAM7_PASSES {
            let (x_start, y_start, x_step, y_step) = pass;
            let (pass_w, pass_h) = adam7_pass_dimensions(header.width, header.height, pass);
            if pass_w == 0 || pass_h == 0 {
                continue;
            }
            let pass_row_bytes = png_row_bytes(pass_w, header.channels, header.bit_depth)?;
            previous.clear();
            previous.resize(pass_row_bytes, 0);
            current.clear();
            current.resize(pass_row_bytes, 0);

            for pass_y in 0..pass_h {
                if let Err(error) = decoder.read_exact(&mut filter) {
                    return Err(decoder_error(decoder.get_mut(), &error));
                }
                if let Err(error) = decoder.read_exact(&mut current) {
                    return Err(decoder_error(decoder.get_mut(), &error));
                }
                unfilter_row(filter[0], &mut current, &previous, header.filter_bpp)?;
                pass_rgba.clear();
                expand_row(
                    &current,
                    pass_w,
                    header.color_type,
                    header.bit_depth,
                    &palette,
                    transparency,
                    &mut pass_rgba,
                )?;
                let dst_y = (y_start + pass_y * y_step) as usize;
                let dst_row_base = dst_y * header.rgba_row_bytes;
                for pass_x in 0..pass_w {
                    let src_idx = pass_x as usize * 4;
                    let dst_x = (x_start + pass_x * x_step) as usize;
                    let dst_idx = dst_row_base + dst_x * 4;
                    full_rgba[dst_idx..dst_idx + 4]
                        .copy_from_slice(&pass_rgba[src_idx..src_idx + 4]);
                }
                std::mem::swap(&mut previous, &mut current);
            }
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

        if let PngOutput::Rows(on_row) = &mut output {
            for row in 0..header.height {
                let start = row as usize * header.rgba_row_bytes;
                on_row(row, &owned_rgba[start..start + header.rgba_row_bytes])?;
            }
        }
    }

    Ok(PngInfo {
        width: header.width,
        height: header.height,
        color_type: header.color_type,
    })
}

pub fn decode_png(bytes: &[u8]) -> Result<DecodedImage, DocsightError> {
    decode_png_with_limits(bytes, None, None)
}

pub fn decode_png_with_limits(
    bytes: &[u8],
    max_pixels: Option<u64>,
    max_raw_bytes: Option<u64>,
) -> Result<DecodedImage, DocsightError> {
    decode_png_reader_with_limits(Cursor::new(bytes), max_pixels, max_raw_bytes)
}

pub fn decode_png_reader_with_limits<R: Read>(
    reader: R,
    max_pixels: Option<u64>,
    max_raw_bytes: Option<u64>,
) -> Result<DecodedImage, DocsightError> {
    let mut rgba = Vec::new();
    let info = decode_png_output_impl::<_, _, fn(u32, &[u8]) -> Result<(), DocsightError>>(
        reader,
        max_pixels,
        max_raw_bytes,
        |_| Ok(()),
        PngOutput::Buffer(&mut rgba),
    )?;
    Ok(DecodedImage {
        width: info.width,
        height: info.height,
        rgba,
    })
}

fn decoder_error<R: Read>(
    reader: &mut IdatChainStreamReader<R>,
    error: &std::io::Error,
) -> DocsightError {
    reader
        .error
        .take()
        .unwrap_or_else(|| malformed_image(format!("PNG image data is not valid zlib: {error}")))
}

fn unfilter_row(
    filter: u8,
    row: &mut [u8],
    previous: &[u8],
    bpp: usize,
) -> Result<(), DocsightError> {
    match filter {
        0 => {}
        1 => {
            for index in bpp..row.len() {
                row[index] = row[index].wrapping_add(row[index - bpp]);
            }
        }
        2 => {
            for index in 0..row.len() {
                row[index] = row[index].wrapping_add(previous[index]);
            }
        }
        3 => {
            for index in 0..row.len() {
                let left = if index >= bpp {
                    u16::from(row[index - bpp])
                } else {
                    0
                };
                let above = u16::from(previous[index]);
                row[index] = row[index].wrapping_add(((left + above) / 2) as u8);
            }
        }
        4 => {
            for index in 0..row.len() {
                let left = if index >= bpp { row[index - bpp] } else { 0 };
                let above = previous[index];
                let upper_left = if index >= bpp {
                    previous[index - bpp]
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
enum TransparencyKind {
    None,
    Palette,
    GrayKey(u16),
    RgbKey([u16; 3]),
}

#[derive(Clone, Copy)]
enum Transparency<'a> {
    None,
    Palette(&'a [u8]),
    GrayKey(u16),
    RgbKey([u16; 3]),
}

fn scale_sample_to_u8(sample: u16, bit_depth: u8) -> u8 {
    match bit_depth {
        1 => (sample as u8) * 255,
        2 => (sample as u8) * 85,
        4 => (sample as u8) * 17,
        8 => sample as u8,
        16 => ((u32::from(sample) + 128) / 257) as u8,
        _ => 0,
    }
}

fn unpack_sub_byte_sample(row: &[u8], pixel_index: usize, bit_depth: u8) -> u8 {
    match bit_depth {
        1 => (row[pixel_index / 8] >> (7 - (pixel_index % 8))) & 0x01,
        2 => (row[pixel_index / 4] >> (6 - 2 * (pixel_index % 4))) & 0x03,
        4 => (row[pixel_index / 2] >> (4 - 4 * (pixel_index % 2))) & 0x0F,
        _ => 0,
    }
}

fn expand_row(
    row: &[u8],
    width: u32,
    color_type: u8,
    bit_depth: u8,
    palette: &[[u8; 3]],
    transparency: Transparency<'_>,
    rgba: &mut Vec<u8>,
) -> Result<(), DocsightError> {
    let pixel_count = width as usize;
    match (color_type, bit_depth) {
        (0, 1 | 2 | 4) => {
            for pixel_index in 0..pixel_count {
                let raw = u16::from(unpack_sub_byte_sample(row, pixel_index, bit_depth));
                let gray = scale_sample_to_u8(raw, bit_depth);
                let alpha = if matches!(transparency, Transparency::GrayKey(key) if raw == key) {
                    0
                } else {
                    255
                };
                rgba.extend_from_slice(&[gray, gray, gray, alpha]);
            }
        }
        (0, 8) => {
            for &sample in &row[..pixel_count] {
                let alpha = if matches!(
                    transparency,
                    Transparency::GrayKey(key) if u16::from(sample) == key
                ) {
                    0
                } else {
                    255
                };
                rgba.extend_from_slice(&[sample, sample, sample, alpha]);
            }
        }
        (0, 16) => {
            for pixel in row.chunks_exact(2).take(pixel_count) {
                let raw = u16::from_be_bytes([pixel[0], pixel[1]]);
                let gray = scale_sample_to_u8(raw, 16);
                let alpha = if matches!(transparency, Transparency::GrayKey(key) if raw == key) {
                    0
                } else {
                    255
                };
                rgba.extend_from_slice(&[gray, gray, gray, alpha]);
            }
        }
        (2, 8) => {
            for pixel in row.chunks_exact(3).take(pixel_count) {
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
        }
        (2, 16) => {
            for pixel in row.chunks_exact(6).take(pixel_count) {
                let r16 = u16::from_be_bytes([pixel[0], pixel[1]]);
                let g16 = u16::from_be_bytes([pixel[2], pixel[3]]);
                let b16 = u16::from_be_bytes([pixel[4], pixel[5]]);
                let alpha = if matches!(transparency, Transparency::RgbKey(keys) if [r16, g16, b16] == keys)
                {
                    0
                } else {
                    255
                };
                rgba.extend_from_slice(&[
                    scale_sample_to_u8(r16, 16),
                    scale_sample_to_u8(g16, 16),
                    scale_sample_to_u8(b16, 16),
                    alpha,
                ]);
            }
        }
        (3, 1 | 2 | 4) => {
            for pixel_index in 0..pixel_count {
                let index = usize::from(unpack_sub_byte_sample(row, pixel_index, bit_depth));
                let color = palette.get(index).ok_or_else(|| {
                    malformed_image("indexed PNG references a missing palette entry")
                })?;
                let alpha = match transparency {
                    Transparency::Palette(table) => table.get(index).copied().unwrap_or(255),
                    _ => 255,
                };
                rgba.extend_from_slice(&[color[0], color[1], color[2], alpha]);
            }
        }
        (3, 8) => {
            for &raw_index in &row[..pixel_count] {
                let index = usize::from(raw_index);
                let color = palette.get(index).ok_or_else(|| {
                    malformed_image("indexed PNG references a missing palette entry")
                })?;
                let alpha = match transparency {
                    Transparency::Palette(table) => table.get(index).copied().unwrap_or(255),
                    _ => 255,
                };
                rgba.extend_from_slice(&[color[0], color[1], color[2], alpha]);
            }
        }
        (4, 8) => {
            for pixel in row.chunks_exact(2).take(pixel_count) {
                rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]]);
            }
        }
        (4, 16) => {
            for pixel in row.chunks_exact(4).take(pixel_count) {
                let gray = scale_sample_to_u8(u16::from_be_bytes([pixel[0], pixel[1]]), 16);
                let alpha = scale_sample_to_u8(u16::from_be_bytes([pixel[2], pixel[3]]), 16);
                rgba.extend_from_slice(&[gray, gray, gray, alpha]);
            }
        }
        (6, 8) => {
            for pixel in row.chunks_exact(4).take(pixel_count) {
                rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], pixel[3]]);
            }
        }
        (6, 16) => {
            for pixel in row.chunks_exact(8).take(pixel_count) {
                rgba.extend_from_slice(&[
                    scale_sample_to_u8(u16::from_be_bytes([pixel[0], pixel[1]]), 16),
                    scale_sample_to_u8(u16::from_be_bytes([pixel[2], pixel[3]]), 16),
                    scale_sample_to_u8(u16::from_be_bytes([pixel[4], pixel[5]]), 16),
                    scale_sample_to_u8(u16::from_be_bytes([pixel[6], pixel[7]]), 16),
                ]);
            }
        }
        (other, _) => {
            return Err(DocsightError::UnsupportedFeature {
                feature: format!("PNG color type {other}"),
            });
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
            super::decode_png_with_limits(&bytes, Some(super::MAX_IMAGE_PIXELS), None),
            Err(crate::DocsightError::ResourceLimit { .. })
        ));
        let truncated = &bytes[..bytes.len() - 12];
        assert!(matches!(
            super::decode_png_with_limits(truncated, Some(super::MAX_IMAGE_PIXELS), None),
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

        for (bit_depth, color_type) in [
            (3_u8, 0_u8),
            (1, 2),
            (2, 2),
            (4, 2),
            (16, 3),
            (4, 4),
            (4, 6),
        ] {
            let invalid_pair = build_png(&[
                (b"IHDR", &build_ihdr(1, 1, bit_depth, color_type)),
                (b"IDAT", &super::deflate(&[0, 0])?),
                (b"IEND", &[]),
            ])?;
            assert!(matches!(
                super::decode_png(&invalid_pair),
                Err(crate::DocsightError::MalformedDocument { .. })
            ));
        }

        let mut bad_interlace_ihdr = build_ihdr(1, 1, 8, 0);
        bad_interlace_ihdr[12] = 2;
        let bad_interlace = build_png(&[
            (b"IHDR", &bad_interlace_ihdr),
            (b"IDAT", &super::deflate(&[0, 0])?),
            (b"IEND", &[]),
        ])?;
        assert!(matches!(
            super::decode_png(&bad_interlace),
            Err(crate::DocsightError::MalformedDocument { .. })
        ));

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
    fn decodes_1_2_4_16_bit_depths_with_exact_trns_matching()
    -> Result<(), Box<dyn std::error::Error>> {
        let gray1_png = build_split_idat_png(
            &build_ihdr(5, 1, 1, 0),
            &[(b"tRNS", &1_u16.to_be_bytes())],
            &[0, 0b1011_0000],
            16,
        )?;
        let gray1 = super::decode_png(&gray1_png)?;
        assert_eq!(gray1.pixel(0, 0), Some([255, 255, 255, 0]));
        assert_eq!(gray1.pixel(1, 0), Some([0, 0, 0, 255]));
        assert_eq!(gray1.pixel(2, 0), Some([255, 255, 255, 0]));
        assert_eq!(gray1.pixel(3, 0), Some([255, 255, 255, 0]));
        assert_eq!(gray1.pixel(4, 0), Some([0, 0, 0, 255]));

        let gray2_png = build_split_idat_png(
            &build_ihdr(4, 1, 2, 0),
            &[(b"tRNS", &2_u16.to_be_bytes())],
            &[0, 0b00_01_10_11],
            16,
        )?;
        let gray2 = super::decode_png(&gray2_png)?;
        assert_eq!(gray2.pixel(0, 0), Some([0, 0, 0, 255]));
        assert_eq!(gray2.pixel(1, 0), Some([85, 85, 85, 255]));
        assert_eq!(gray2.pixel(2, 0), Some([170, 170, 170, 0]));
        assert_eq!(gray2.pixel(3, 0), Some([255, 255, 255, 255]));

        let gray4_png = build_split_idat_png(
            &build_ihdr(3, 1, 4, 0),
            &[(b"tRNS", &0x000A_u16.to_be_bytes())],
            &[0, 0x0A, 0xF0],
            16,
        )?;
        let gray4 = super::decode_png(&gray4_png)?;
        assert_eq!(gray4.pixel(0, 0), Some([0, 0, 0, 255]));
        assert_eq!(gray4.pixel(1, 0), Some([170, 170, 170, 0]));
        assert_eq!(gray4.pixel(2, 0), Some([255, 255, 255, 255]));

        let palette_4: [u8; 12] = [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0];
        let indexed1_png = build_split_idat_png(
            &build_ihdr(3, 1, 1, 3),
            &[(b"PLTE", &palette_4[..6]), (b"tRNS", &[255, 64])],
            &[0, 0b010_00000],
            16,
        )?;
        let indexed1 = super::decode_png(&indexed1_png)?;
        assert_eq!(indexed1.pixel(0, 0), Some([255, 0, 0, 255]));
        assert_eq!(indexed1.pixel(1, 0), Some([0, 255, 0, 64]));
        assert_eq!(indexed1.pixel(2, 0), Some([255, 0, 0, 255]));

        let indexed2_png = build_split_idat_png(
            &build_ihdr(4, 1, 2, 3),
            &[(b"PLTE", &palette_4), (b"tRNS", &[10, 20, 30, 40])],
            &[0, 0b00_01_10_11],
            16,
        )?;
        let indexed2 = super::decode_png(&indexed2_png)?;
        assert_eq!(indexed2.pixel(0, 0), Some([255, 0, 0, 10]));
        assert_eq!(indexed2.pixel(1, 0), Some([0, 255, 0, 20]));
        assert_eq!(indexed2.pixel(2, 0), Some([0, 0, 255, 30]));
        assert_eq!(indexed2.pixel(3, 0), Some([255, 255, 0, 40]));

        let indexed4_png = build_split_idat_png(
            &build_ihdr(3, 1, 4, 3),
            &[(b"PLTE", &palette_4), (b"tRNS", &[255, 128])],
            &[0, 0x31, 0x20],
            16,
        )?;
        let indexed4 = super::decode_png(&indexed4_png)?;
        assert_eq!(indexed4.pixel(0, 0), Some([255, 255, 0, 255]));
        assert_eq!(indexed4.pixel(1, 0), Some([0, 255, 0, 128]));
        assert_eq!(indexed4.pixel(2, 0), Some([0, 0, 255, 255]));

        let gray16_rows = vec![
            vec![0x00, 0x00, 0x12, 0x34, 0x12, 0x35, 0xFF, 0xFF],
            vec![0x80, 0x80, 0x40, 0x40, 0x01, 0x01, 0xFE, 0xFE],
        ];
        let gray16_png = build_split_idat_png(
            &build_ihdr(4, 2, 16, 0),
            &[(b"tRNS", &0x1234_u16.to_be_bytes())],
            &filtered_rows(&gray16_rows, &[1, 4], 2),
            11,
        )?;
        let gray16 = super::decode_png(&gray16_png)?;
        assert_eq!(gray16.pixel(0, 0), Some([0, 0, 0, 255]));
        assert_eq!(gray16.pixel(1, 0), Some([0x12, 0x12, 0x12, 0]));
        assert_eq!(gray16.pixel(2, 0), Some([0x12, 0x12, 0x12, 255]));
        assert_eq!(gray16.pixel(3, 0), Some([255, 255, 255, 255]));
        assert_eq!(gray16.pixel(0, 1), Some([0x80, 0x80, 0x80, 255]));
        assert_eq!(gray16.pixel(2, 1), Some([1, 1, 1, 255]));

        let rgb16_rows = vec![vec![
            0x10, 0x10, 0x20, 0x20, 0x30, 0x30, 0x10, 0x11, 0x20, 0x20, 0x30, 0x30,
        ]];
        let rgb16_trns = [0x10, 0x10, 0x20, 0x20, 0x30, 0x30];
        let rgb16_png = build_split_idat_png(
            &build_ihdr(2, 1, 16, 2),
            &[(b"tRNS", &rgb16_trns)],
            &filtered_rows(&rgb16_rows, &[1], 6),
            13,
        )?;
        let rgb16 = super::decode_png(&rgb16_png)?;
        assert_eq!(rgb16.pixel(0, 0), Some([0x10, 0x20, 0x30, 0]));
        assert_eq!(rgb16.pixel(1, 0), Some([0x10, 0x20, 0x30, 255]));

        let ga16_rows = vec![vec![0x80, 0x80, 0x40, 0x40, 0xFF, 0xFF, 0x00, 0x00]];
        let ga16_png = build_split_idat_png(
            &build_ihdr(2, 1, 16, 4),
            &[],
            &filtered_rows(&ga16_rows, &[3], 4),
            13,
        )?;
        let ga16 = super::decode_png(&ga16_png)?;
        assert_eq!(ga16.pixel(0, 0), Some([0x80, 0x80, 0x80, 0x40]));
        assert_eq!(ga16.pixel(1, 0), Some([255, 255, 255, 0]));

        let rgba16_rows = vec![vec![
            0x11, 0x11, 0x22, 0x22, 0x33, 0x33, 0x44, 0x44, 0xAA, 0xAA, 0xBB, 0xBB, 0xCC, 0xCC,
            0xDD, 0xDD,
        ]];
        let rgba16_png = build_split_idat_png(
            &build_ihdr(2, 1, 16, 6),
            &[],
            &filtered_rows(&rgba16_rows, &[4], 8),
            13,
        )?;
        let rgba16 = super::decode_png(&rgba16_png)?;
        assert_eq!(rgba16.pixel(0, 0), Some([0x11, 0x22, 0x33, 0x44]));
        assert_eq!(rgba16.pixel(1, 0), Some([0xAA, 0xBB, 0xCC, 0xDD]));
        Ok(())
    }

    #[test]
    fn decodes_adam7_interlaced_pngs_across_dimensions_and_bit_depths()
    -> Result<(), Box<dyn std::error::Error>> {
        for (width, height) in [(1_u32, 1_u32), (3, 5), (9, 11), (17, 13)] {
            let rgba: Vec<u8> = (0..(width * height) as usize)
                .flat_map(|i| {
                    [
                        ((i * 37) % 256) as u8,
                        ((i * 73 + 11) % 256) as u8,
                        ((i * 19 + 5) % 256) as u8,
                        ((i * 53 + 29) % 256) as u8,
                    ]
                })
                .collect();
            let mut raw = Vec::new();
            for (pass_idx, pass) in super::ADAM7_PASSES.iter().enumerate() {
                let (x_start, y_start, x_step, y_step) = *pass;
                let (pass_w, pass_h) = super::adam7_pass_dimensions(width, height, *pass);
                if pass_w == 0 || pass_h == 0 {
                    continue;
                }
                let mut rows = Vec::with_capacity(pass_h as usize);
                for py in 0..pass_h {
                    let y = y_start + py * y_step;
                    let mut row = Vec::with_capacity(pass_w as usize * 4);
                    for px in 0..pass_w {
                        let x = x_start + px * x_step;
                        let idx = (y * width + x) as usize * 4;
                        row.extend_from_slice(&rgba[idx..idx + 4]);
                    }
                    rows.push(row);
                }
                let filters: Vec<u8> = (0..pass_h as usize)
                    .map(|r| ((r + pass_idx) % 5) as u8)
                    .collect();
                raw.extend_from_slice(&filtered_rows(&rows, &filters, 4));
            }
            let mut ihdr = build_ihdr(width, height, 8, 6);
            ihdr[12] = 1;
            let png = build_split_idat_png(&ihdr, &[], &raw, 23)?;
            let decoded = super::decode_png(&png)?;
            assert_eq!((decoded.width, decoded.height), (width, height));
            assert_eq!(decoded.rgba, rgba);

            let mut streamed = Vec::with_capacity(rgba.len());
            super::decode_png_rows(std::io::Cursor::new(&png), |_, row| {
                streamed.extend_from_slice(row);
                Ok(())
            })?;
            assert_eq!(streamed, rgba);
        }

        let width = 7_u32;
        let height = 5_u32;
        let samples: Vec<u8> = (0..(width * height) as usize)
            .map(|i| (i % 4) as u8)
            .collect();
        let mut raw_2bit = Vec::new();
        for pass in super::ADAM7_PASSES {
            let (x_start, y_start, x_step, y_step) = pass;
            let (pass_w, pass_h) = super::adam7_pass_dimensions(width, height, pass);
            if pass_w == 0 || pass_h == 0 {
                continue;
            }
            let row_len = (pass_w as usize * 2).div_ceil(8);
            for py in 0..pass_h {
                raw_2bit.push(0);
                let mut row = vec![0_u8; row_len];
                let y = y_start + py * y_step;
                for px in 0..pass_w {
                    let x = x_start + px * x_step;
                    let val = samples[(y * width + x) as usize];
                    let shift = 6 - 2 * (px as usize % 4);
                    row[px as usize / 4] |= val << shift;
                }
                raw_2bit.extend_from_slice(&row);
            }
        }
        let mut ihdr2 = build_ihdr(width, height, 2, 0);
        ihdr2[12] = 1;
        let png2 = build_split_idat_png(&ihdr2, &[], &raw_2bit, 17)?;
        let decoded2 = super::decode_png(&png2)?;
        for y in 0..height {
            for x in 0..width {
                let expected = samples[(y * width + x) as usize] * 85;
                assert_eq!(
                    decoded2.pixel(x, y),
                    Some([expected, expected, expected, 255])
                );
            }
        }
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
        assert_eq!(decoded_rgba.pixel(0, 0).map(|p| p[3]), Some(0));
        Ok(())
    }

    #[test]
    fn stream_writer_and_row_decoder_round_trip_rgb_rgba_odd_wide_and_multi_idat()
    -> Result<(), Box<dyn std::error::Error>> {
        for (width, height) in [(1_u32, 1_u32), (17, 13), (333, 5)] {
            let rgb: Vec<u8> = (0..(width * height) as usize)
                .flat_map(|i| {
                    [
                        (i.wrapping_mul(37) % 256) as u8,
                        (i.wrapping_mul(91) % 256) as u8,
                        (i.wrapping_mul(17) % 256) as u8,
                    ]
                })
                .collect();
            let mut stream_out = Vec::new();
            let mut writer = super::PngStreamWriter::new_rgb(&mut stream_out, width, height)?;
            for row in rgb.chunks_exact(width as usize * 3) {
                writer.write_row(row)?;
            }
            writer.finish()?;
            assert_eq!(stream_out, encode_png(width, height, &rgb)?);

            let mut decoded_rows = Vec::new();
            let info = super::decode_png_rows(std::io::Cursor::new(&stream_out), |y, row| {
                decoded_rows.push((y, row.to_vec()));
                Ok(())
            })?;
            assert_eq!(
                (info.width, info.height, info.color_type),
                (width, height, 2)
            );
            let full = super::decode_png(&stream_out)?;
            assert_eq!(decoded_rows.len(), height as usize);
            for (y, row) in decoded_rows {
                let start = y as usize * width as usize * 4;
                assert_eq!(
                    row.as_slice(),
                    &full.rgba[start..start + width as usize * 4]
                );
            }

            let rgba: Vec<u8> = (0..(width * height) as usize)
                .flat_map(|i| {
                    [
                        (i.wrapping_mul(29) % 256) as u8,
                        (i.wrapping_mul(53) % 256) as u8,
                        (i.wrapping_mul(71) % 256) as u8,
                        (i.wrapping_mul(19) % 256) as u8,
                    ]
                })
                .collect();
            let rgba_png = super::encode_png_rgba_to(width, height, &rgba, Vec::new())?;
            let decoded_rgba = super::decode_png(&rgba_png)?;
            assert_eq!(decoded_rgba.rgba, rgba);
            let mut streamed_rgba = Vec::with_capacity(rgba.len());
            super::decode_png_rows(std::io::Cursor::new(&rgba_png), |_, row| {
                streamed_rgba.extend_from_slice(row);
                Ok(())
            })?;
            assert_eq!(streamed_rgba, rgba);
        }

        let wide = 256_u32;
        let tall = 200_u32;
        let mut state = 0x9e37_79b9_u32;
        let mut noisy = Vec::with_capacity((wide * tall * 3) as usize);
        for _ in 0..(wide * tall * 3) {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            noisy.push((state & 0xff) as u8);
        }
        let multi_png = encode_png(wide, tall, &noisy)?;
        let mut idat_count = 0_usize;
        let mut total_idat_bytes = 0_usize;
        let mut cursor = 8_usize;
        while cursor < multi_png.len() {
            let len = u32::from_be_bytes([
                multi_png[cursor],
                multi_png[cursor + 1],
                multi_png[cursor + 2],
                multi_png[cursor + 3],
            ]) as usize;
            let kind = &multi_png[cursor + 4..cursor + 8];
            if kind == b"IDAT" {
                assert!(len <= super::IDAT_CHUNK_BYTES);
                total_idat_bytes += len;
                idat_count += 1;
            }
            if kind == b"IEND" {
                break;
            }
            cursor += 12 + len;
        }
        assert!(total_idat_bytes > super::IDAT_CHUNK_BYTES);
        assert!(idat_count > 1);
        let mut streamed_noisy = Vec::with_capacity(noisy.len());
        super::decode_png_rows(std::io::Cursor::new(&multi_png), |_, row| {
            for pixel in row.chunks_exact(4) {
                streamed_noisy.extend_from_slice(&pixel[..3]);
            }
            Ok(())
        })?;
        assert_eq!(streamed_noisy, noisy);

        let mut short_writer = super::PngStreamWriter::new_rgb(Vec::new(), 2, 2)?;
        short_writer.write_row(&[0; 6])?;
        assert!(short_writer.finish().is_err());

        let mut extra_writer = super::PngStreamWriter::new_rgb(Vec::new(), 1, 1)?;
        extra_writer.write_row(&[0; 3])?;
        assert!(extra_writer.write_row(&[0; 3]).is_err());
        Ok(())
    }

    #[test]
    fn decode_png_rows_allows_tight_raw_limit_and_rejects_oversized_payload()
    -> Result<(), Box<dyn std::error::Error>> {
        let tiny = encode_png(1, 1, &[12, 34, 56])?;
        let mut pixels = Vec::new();
        let info = super::decode_png_rows_with_limits(
            std::io::Cursor::new(&tiny),
            Some(1),
            Some(4),
            |_, row| {
                pixels.extend_from_slice(row);
                Ok(())
            },
        )?;
        assert_eq!((info.width, info.height, info.color_type), (1, 1, 2));
        assert_eq!(pixels, vec![12, 34, 56, 255]);

        assert!(matches!(
            super::decode_png_rows_with_limits(
                std::io::Cursor::new(&tiny),
                Some(1),
                Some(3),
                |_, _| Ok(()),
            ),
            Err(crate::DocsightError::ResourceLimit { limit: 3, .. })
        ));

        let mut oversized_idat = vec![0_u8; 69];
        oversized_idat[0] = 0x78;
        let mut bad_png = Vec::new();
        bad_png.extend_from_slice(&super::SIGNATURE);
        super::append_chunk(&mut bad_png, b"IHDR", &build_ihdr(1, 1, 8, 2))?;
        super::append_chunk(&mut bad_png, b"IDAT", &oversized_idat)?;
        super::append_chunk(&mut bad_png, b"IEND", &[])?;
        assert!(matches!(
            super::decode_png_rows_with_limits(
                std::io::Cursor::new(&bad_png),
                Some(1),
                Some(4),
                |_, _| Ok(()),
            ),
            Err(crate::DocsightError::ResourceLimit { limit: 68, .. })
        ));
        Ok(())
    }
}
