use crate::function::PdfFunction;
use crate::icc::IccProfile;
use crate::syntax::{Value, malformed};
use docsight_core::{DecodedImage, DocsightError};
use smallvec::{SmallVec, smallvec};
use std::io::{self, Read};
use std::sync::Arc;

const MAX_CHANNELS: usize = 4;

#[derive(Clone, Debug)]
pub(crate) enum ImageColorSpace {
    Gray,
    Rgb,
    Cmyk,
    Indexed {
        base: Box<ImageColorSpace>,
        high: u16,
        table: Vec<u8>,
    },
    CalGray {
        white: [f32; 3],
        gamma: f32,
    },
    CalRgb {
        white: [f32; 3],
        gamma: [f32; 3],
        matrix: [f32; 9],
    },
    Lab {
        white: [f32; 3],
        range: [f32; 4],
    },
    Separation {
        name: String,
        alternate: Box<ImageColorSpace>,
        transform: Box<PdfFunction>,
    },
    DeviceN {
        names: Vec<String>,
        alternate: Box<ImageColorSpace>,
        transform: Box<PdfFunction>,
    },
    IccProfile(Arc<IccProfile>),
}

impl ImageColorSpace {
    pub(crate) fn components(&self) -> usize {
        match self {
            Self::Gray | Self::CalGray { .. } | Self::Indexed { .. } | Self::Separation { .. } => 1,
            Self::Rgb | Self::CalRgb { .. } | Self::Lab { .. } => 3,
            Self::Cmyk => 4,
            Self::DeviceN { names, .. } => names.len(),
            Self::IccProfile(profile) => profile.components(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CodecImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) components: u8,
    pub(crate) data: Vec<u8>,
    pub(crate) alpha: Option<Vec<u8>>,
    pub(crate) color: CodecColor,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CodecColor {
    Gray,
    Rgb,
    Cmyk,
}

pub(crate) fn image_error(message: impl Into<String>) -> DocsightError {
    malformed(format!("PDF image {}", message.into()))
}

pub(crate) fn unsupported_image(feature: impl Into<String>) -> DocsightError {
    DocsightError::UnsupportedFeature {
        feature: format!("PDF image {}", feature.into()),
    }
}

#[cfg(test)]
pub(crate) fn image_limit() -> DocsightError {
    image_limit_with(crate::raster::MAX_RASTER_PIXELS)
}

pub(crate) fn image_limit_with(limit: u64) -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "PDF image pixels".to_owned(),
        limit,
    }
}

pub(crate) fn check_dimensions_with_limit(
    width: i64,
    height: i64,
    max_raster_pixels: Option<u64>,
) -> Result<(u32, u32), DocsightError> {
    if width <= 0 || height <= 0 {
        return Err(image_error("dimensions must be positive"));
    }
    let width = u32::try_from(width).map_err(|_| image_error("width is out of range"))?;
    let height = u32::try_from(height).map_err(|_| image_error("height is out of range"))?;
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| image_limit_with(max_raster_pixels.unwrap_or(u64::MAX)))?;
    if let Some(limit) = max_raster_pixels
        && pixels > limit
    {
        return Err(image_limit_with(limit));
    }
    Ok((width, height))
}

#[cfg(test)]
pub(crate) fn unpack_samples(
    data: &[u8],
    width: u32,
    height: u32,
    bits: u8,
    components: usize,
    max_raster_pixels: u64,
) -> Result<Vec<u16>, DocsightError> {
    let limit = || image_limit_with(max_raster_pixels);
    if components == 0 || components > MAX_CHANNELS {
        return Err(image_error("component count is unsupported"));
    }
    let max_sample = sample_max(bits)?;
    let row_bits = (width as usize)
        .checked_mul(components)
        .and_then(|value| value.checked_mul(usize::from(bits)))
        .ok_or_else(limit)?;
    let row_bytes = row_bits.div_ceil(8);
    let expected = row_bytes.checked_mul(height as usize).ok_or_else(limit)?;
    if data.len() != expected {
        return Err(image_error(format!(
            "sample data has {} bytes, expected {expected}",
            data.len()
        )));
    }
    let sample_count = (width as usize)
        .checked_mul(height as usize)
        .and_then(|value| value.checked_mul(components))
        .ok_or_else(limit)?;
    let mut samples = Vec::with_capacity(sample_count);
    match bits {
        8 => samples.extend(data.iter().copied().map(u16::from)),
        16 => {
            for pair in data.chunks_exact(2) {
                samples.push(u16::from_be_bytes([pair[0], pair[1]]));
            }
        }
        _ => {
            for row in data.chunks_exact(row_bytes) {
                for index in 0..width as usize * components {
                    let bit_offset = index * usize::from(bits);
                    let byte = row[bit_offset / 8];
                    let shift = 8 - usize::from(bits) - (bit_offset % 8);
                    let value = u16::from(byte >> shift) & max_sample;
                    samples.push(value);
                }
            }
        }
    }
    Ok(samples)
}

pub(crate) fn sample_max(bits: u8) -> Result<u16, DocsightError> {
    match bits {
        1 => Ok(1),
        2 => Ok(3),
        4 => Ok(15),
        8 => Ok(255),
        16 => Ok(u16::MAX),
        _ => Err(image_error(format!(
            "BitsPerComponent {bits} is unsupported"
        ))),
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DecodeRange {
    pub(crate) min: f32,
    pub(crate) max: f32,
}

impl DecodeRange {
    pub(crate) fn apply(self, sample: u16, max_sample: u16) -> f32 {
        let normalized = f32::from(sample) / f32::from(max_sample);
        self.min + normalized * (self.max - self.min)
    }
}

pub(crate) fn decode_ranges(
    values: &[f32],
    components: usize,
) -> Result<Vec<DecodeRange>, DocsightError> {
    let expected = components * 2;
    if values.len() != expected {
        return Err(image_error(format!(
            "Decode has {} entries, expected {expected}",
            values.len()
        )));
    }
    Ok(values
        .chunks_exact(2)
        .map(|pair| DecodeRange {
            min: pair[0],
            max: pair[1],
        })
        .collect())
}

pub(crate) fn default_decode_ranges(components: usize) -> Vec<DecodeRange> {
    vec![DecodeRange { min: 0.0, max: 1.0 }; components]
}

pub(crate) fn parse_decode_values(values: &[Value]) -> Result<Vec<f32>, DocsightError> {
    let mut decoded = Vec::with_capacity(values.len());
    for value in values {
        let number = match value {
            Value::Int(value) => *value as f32,
            Value::Real(value) => *value,
            _ => return Err(image_error("Decode must contain numbers")),
        };
        if !number.is_finite() {
            return Err(image_error("Decode contains a non-finite value"));
        }
        decoded.push(number);
    }
    Ok(decoded)
}

pub(crate) struct ColorKeyRange {
    pub min: u16,
    pub max: u16,
}

#[cfg(test)]
pub(crate) struct SampleRender<'a> {
    pub width: u32,
    pub height: u32,
    pub samples: &'a [u16],
    pub bits: u8,
    pub space: &'a ImageColorSpace,
    pub ranges: &'a [DecodeRange],
    pub alpha: Option<&'a [u8]>,
    pub color_key: Option<&'a [ColorKeyRange]>,
}

pub(crate) struct SampleStreamSpec<'a> {
    pub width: u32,
    pub height: u32,
    pub bits: u8,
    pub space: &'a ImageColorSpace,
    pub ranges: &'a [DecodeRange],
    pub alpha: Option<&'a [u8]>,
    pub color_key: Option<&'a [ColorKeyRange]>,
    pub max_raster_pixels: u64,
}

pub(crate) fn decode_samples_to_rgba_streaming<R: Read>(
    mut reader: R,
    spec: SampleStreamSpec<'_>,
) -> Result<Vec<u8>, DocsightError> {
    let SampleStreamSpec {
        width,
        height,
        bits,
        space,
        ranges,
        alpha,
        color_key,
        max_raster_pixels,
    } = spec;
    let limit = || image_limit_with(max_raster_pixels);
    let max_sample = sample_max(bits)?;
    let components = space.components();
    if components == 0 {
        return Err(image_error("component count is unsupported"));
    }
    if ranges.len() != components {
        return Err(image_error("Decode ranges do not match the color space"));
    }
    let pixel_count_u64 = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(limit)?;
    if pixel_count_u64 > max_raster_pixels {
        return Err(limit());
    }
    let pixel_count = usize::try_from(pixel_count_u64).map_err(|_| limit())?;
    let width_usize = usize::try_from(width).map_err(|_| limit())?;
    if let Some(values) = alpha
        && values.len() != pixel_count
    {
        return Err(image_error(
            "alpha buffer does not match the image dimensions",
        ));
    }
    if let Some(keys) = color_key
        && keys.len() != components
    {
        return Err(image_error(
            "Mask color-key ranges do not match the color space",
        ));
    }
    let row_bits = width_usize
        .checked_mul(components)
        .and_then(|value| value.checked_mul(usize::from(bits)))
        .ok_or_else(limit)?;
    let row_bytes = row_bits.div_ceil(8);
    let rgba_bytes = pixel_count.checked_mul(4).ok_or_else(limit)?;
    let mut raw_row = vec![0_u8; row_bytes];
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(rgba_bytes).map_err(|_| limit())?;
    let mut sample_buf: SmallVec<[u16; MAX_CHANNELS]> = smallvec![0_u16; components];
    let mut mapped: SmallVec<[f32; MAX_CHANNELS]> = smallvec![0.0_f32; components];
    let mut pixel_index = 0_usize;
    for _ in 0..height {
        read_exact_stream(&mut reader, &mut raw_row, "PDF image sample stream")?;
        for x in 0..width_usize {
            unpack_pixel_samples(
                &raw_row,
                x,
                bits,
                components,
                max_sample,
                &mut sample_buf[..components],
            );
            for ((value, sample), range) in mapped[..components]
                .iter_mut()
                .zip(&sample_buf[..components])
                .zip(ranges)
            {
                *value = range.apply(*sample, max_sample);
            }
            let color_rgba = color_to_rgba(space, &mapped[..components], max_raster_pixels)?;
            let mut alpha_value = match alpha {
                Some(values) => {
                    let external = values.get(pixel_index).copied().ok_or_else(|| {
                        image_error("alpha buffer does not match the image dimensions")
                    })?;
                    u8::try_from(u16::from(color_rgba[3]) * u16::from(external) / 255)
                        .map_err(|_| image_error("combined alpha sample is out of range"))?
                }
                None => color_rgba[3],
            };
            if let Some(keys) = color_key {
                let keyed = sample_buf[..components]
                    .iter()
                    .zip(keys)
                    .all(|(sample, range)| *sample >= range.min && *sample <= range.max);
                if keyed {
                    alpha_value = 0;
                }
            }
            rgba.extend_from_slice(&[color_rgba[0], color_rgba[1], color_rgba[2], alpha_value]);
            pixel_index += 1;
        }
    }
    let mut extra = [0_u8; 1];
    loop {
        match reader.read(&mut extra) {
            Ok(0) => break,
            Ok(_) => {
                return Err(image_error(
                    "sample data has more bytes than declared dimensions",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(crate::filters::unwrap_stream_io_error(
                    error,
                    "PDF image sample stream",
                ));
            }
        }
    }
    Ok(rgba)
}

pub(crate) fn decode_gray_samples_to_alpha_streaming<R: Read>(
    mut reader: R,
    width: u32,
    height: u32,
    bits: u8,
    range: DecodeRange,
    max_raster_pixels: u64,
) -> Result<Vec<u8>, DocsightError> {
    let limit = || image_limit_with(max_raster_pixels);
    let max_sample = sample_max(bits)?;
    let pixel_count_u64 = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(limit)?;
    if pixel_count_u64 > max_raster_pixels {
        return Err(limit());
    }
    let pixel_count = usize::try_from(pixel_count_u64).map_err(|_| limit())?;
    let width_usize = usize::try_from(width).map_err(|_| limit())?;
    let row_bits = width_usize
        .checked_mul(usize::from(bits))
        .ok_or_else(limit)?;
    let row_bytes = row_bits.div_ceil(8);
    let mut raw_row = vec![0_u8; row_bytes];
    let mut alpha = Vec::new();
    alpha.try_reserve_exact(pixel_count).map_err(|_| limit())?;
    let mut sample_buf = [0_u16; 1];
    for _ in 0..height {
        read_exact_stream(&mut reader, &mut raw_row, "PDF soft mask sample stream")?;
        for x in 0..width_usize {
            unpack_pixel_samples(&raw_row, x, bits, 1, max_sample, &mut sample_buf);
            alpha.push(to_byte(range.apply(sample_buf[0], max_sample)));
        }
    }
    let mut extra = [0_u8; 1];
    loop {
        match reader.read(&mut extra) {
            Ok(0) => break,
            Ok(_) => {
                return Err(image_error(
                    "sample data has more bytes than declared dimensions",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(crate::filters::unwrap_stream_io_error(
                    error,
                    "PDF soft mask sample stream",
                ));
            }
        }
    }
    Ok(alpha)
}

fn read_exact_stream<R: Read>(
    reader: &mut R,
    dst: &mut [u8],
    context: &str,
) -> Result<(), DocsightError> {
    let mut written = 0_usize;
    while written < dst.len() {
        match reader.read(&mut dst[written..]) {
            Ok(0) => {
                return Err(image_error(format!(
                    "sample data is shorter than expected ({context})"
                )));
            }
            Ok(read) => written += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(crate::filters::unwrap_stream_io_error(error, context)),
        }
    }
    Ok(())
}

fn unpack_pixel_samples(
    row: &[u8],
    pixel_x: usize,
    bits: u8,
    components: usize,
    max_sample: u16,
    out: &mut [u16],
) {
    let base_index = pixel_x * components;
    match bits {
        8 => {
            for (slot, &byte) in out
                .iter_mut()
                .zip(&row[base_index..base_index + components])
            {
                *slot = u16::from(byte);
            }
        }
        16 => {
            let start = base_index * 2;
            for (slot, pair) in out
                .iter_mut()
                .zip(row[start..start + components * 2].chunks_exact(2))
            {
                *slot = u16::from_be_bytes([pair[0], pair[1]]);
            }
        }
        _ => {
            let bits_usize = usize::from(bits);
            for (c, slot) in out.iter_mut().enumerate() {
                let bit_offset = (base_index + c) * bits_usize;
                let byte = row[bit_offset / 8];
                let shift = 8 - bits_usize - (bit_offset % 8);
                *slot = u16::from(byte >> shift) & max_sample;
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn rgba_from_samples(request: SampleRender<'_>) -> Result<Vec<u8>, DocsightError> {
    let SampleRender {
        width,
        height,
        samples,
        bits,
        space,
        ranges,
        alpha,
        color_key,
    } = request;
    let max_sample = sample_max(bits)?;
    let components = space.components();
    if samples.len() != width as usize * height as usize * components {
        return Err(image_error(
            "decoded sample buffer does not match the image",
        ));
    }
    if ranges.len() != components {
        return Err(image_error("Decode ranges do not match the color space"));
    }
    if let Some(values) = alpha
        && values.len() != width as usize * height as usize
    {
        return Err(image_error(
            "alpha buffer does not match the image dimensions",
        ));
    }
    if let Some(keys) = color_key
        && keys.len() != components
    {
        return Err(image_error(
            "Mask color-key ranges do not match the color space",
        ));
    }
    let quad = usize::try_from(width)
        .ok()
        .and_then(|value| value.checked_mul(height as usize))
        .and_then(|value| value.checked_mul(4))
        .ok_or_else(image_limit)?;
    let mut rgba = Vec::with_capacity(quad);
    let mut mapped: SmallVec<[f32; MAX_CHANNELS]> = smallvec![0.0; components];
    for (pixel, chunk) in samples.chunks_exact(components).enumerate() {
        for ((value, sample), range) in mapped.iter_mut().zip(chunk).zip(ranges) {
            *value = range.apply(*sample, max_sample);
        }
        let color_rgba = color_to_rgba(space, &mapped, crate::raster::MAX_RASTER_PIXELS)?;
        let mut alpha_value = match alpha {
            Some(values) => {
                let external = values.get(pixel).copied().ok_or_else(|| {
                    image_error("alpha buffer does not match the image dimensions")
                })?;
                u8::try_from(u16::from(color_rgba[3]) * u16::from(external) / 255)
                    .map_err(|_| image_error("combined alpha sample is out of range"))?
            }
            None => color_rgba[3],
        };
        if let Some(keys) = color_key {
            let keyed = chunk
                .iter()
                .zip(keys)
                .all(|(sample, range)| *sample >= range.min && *sample <= range.max);
            if keyed {
                alpha_value = 0;
            }
        }
        rgba.extend_from_slice(&[color_rgba[0], color_rgba[1], color_rgba[2], alpha_value]);
    }
    Ok(rgba)
}

pub(crate) fn color_space_to_rgba(
    space: &ImageColorSpace,
    values: &[f32],
) -> Result<[u8; 4], DocsightError> {
    color_to_rgba(space, values, u64::MAX)
}

fn color_to_rgba(
    space: &ImageColorSpace,
    values: &[f32],
    max_raster_pixels: u64,
) -> Result<[u8; 4], DocsightError> {
    if values.len() != space.components() {
        return Err(image_error(
            "color value count does not match the active color space",
        ));
    }
    Ok(match space {
        ImageColorSpace::Gray => {
            let value = to_byte(values[0]);
            [value, value, value, 255]
        }
        ImageColorSpace::Rgb => [
            to_byte(values[0]),
            to_byte(values[1]),
            to_byte(values[2]),
            255,
        ],
        ImageColorSpace::Cmyk => {
            let rgb = cmyk_to_rgb(values[0], values[1], values[2], values[3]);
            [rgb[0], rgb[1], rgb[2], 255]
        }
        ImageColorSpace::Indexed { base, high, table } => {
            let index = values[0].round().clamp(0.0, f32::from(*high)) as usize;
            let base_components = base.components();
            let offset = index
                .checked_mul(base_components)
                .ok_or_else(|| image_limit_with(max_raster_pixels))?;
            let end = offset
                .checked_add(base_components)
                .ok_or_else(|| image_limit_with(max_raster_pixels))?;
            if end > table.len() {
                return Err(image_error(
                    "Indexed palette is shorter than its high index",
                ));
            }
            let mut base_values: SmallVec<[f32; MAX_CHANNELS]> = smallvec![0.0; base_components];
            for (value, sample) in base_values.iter_mut().zip(&table[offset..end]) {
                *value = f32::from(*sample) / 255.0;
            }
            color_to_rgba(base, &base_values, max_raster_pixels)?
        }
        ImageColorSpace::CalGray { white, gamma } => {
            let linear = values[0].clamp(0.0, 1.0).powf(gamma.clamp(0.01, 100.0));
            let rgb = xyz_to_rgb(
                white[0] * linear,
                white[1] * linear,
                white[2] * linear,
                *white,
            );
            [rgb[0], rgb[1], rgb[2], 255]
        }
        ImageColorSpace::CalRgb {
            white,
            gamma,
            matrix,
        } => {
            let linear = [
                values[0].clamp(0.0, 1.0).powf(gamma[0].clamp(0.01, 100.0)),
                values[1].clamp(0.0, 1.0).powf(gamma[1].clamp(0.01, 100.0)),
                values[2].clamp(0.0, 1.0).powf(gamma[2].clamp(0.01, 100.0)),
            ];
            let x = matrix[0] * linear[0] + matrix[3] * linear[1] + matrix[6] * linear[2];
            let y = matrix[1] * linear[0] + matrix[4] * linear[1] + matrix[7] * linear[2];
            let z = matrix[2] * linear[0] + matrix[5] * linear[1] + matrix[8] * linear[2];
            let rgb = xyz_to_rgb(x, y, z, *white);
            [rgb[0], rgb[1], rgb[2], 255]
        }
        ImageColorSpace::Lab { white, range } => {
            let l = values[0].clamp(0.0, 1.0) * 100.0;
            let a = range[0] + values[1].clamp(0.0, 1.0) * (range[1] - range[0]);
            let b = range[2] + values[2].clamp(0.0, 1.0) * (range[3] - range[2]);
            let fy = (l + 16.0) / 116.0;
            let fx = fy + a / 500.0;
            let fz = fy - b / 200.0;
            let x = white[0] * lab_curve(fx);
            let y = white[1] * lab_curve(fy);
            let z = white[2] * lab_curve(fz);
            let rgb = xyz_to_rgb(x, y, z, *white);
            [rgb[0], rgb[1], rgb[2], 255]
        }
        ImageColorSpace::Separation {
            name,
            alternate,
            transform,
        } => {
            if name == "None" {
                return Ok([0, 0, 0, 0]);
            }
            if name == "All" {
                let tint = values[0].clamp(0.0, 1.0);
                return match alternate.as_ref() {
                    ImageColorSpace::Cmyk => {
                        color_to_rgba(alternate, &[tint, tint, tint, tint], max_raster_pixels)
                    }
                    ImageColorSpace::Gray => {
                        color_to_rgba(alternate, &[1.0 - tint], max_raster_pixels)
                    }
                    ImageColorSpace::Rgb => {
                        let v = 1.0 - tint;
                        color_to_rgba(alternate, &[v, v, v], max_raster_pixels)
                    }
                    _ => {
                        let mut alt_values = Vec::with_capacity(alternate.components());
                        transform.eval(values, &mut alt_values)?;
                        color_to_rgba(alternate, &alt_values, max_raster_pixels)
                    }
                };
            }
            let mut alt_values = Vec::with_capacity(alternate.components());
            transform.eval(values, &mut alt_values)?;
            color_to_rgba(alternate, &alt_values, max_raster_pixels)?
        }
        ImageColorSpace::DeviceN {
            names,
            alternate,
            transform,
        } => {
            if names.iter().all(|name| name == "None") {
                return Ok([0, 0, 0, 0]);
            }
            let mut alt_values = Vec::with_capacity(alternate.components());
            transform.eval(values, &mut alt_values)?;
            color_to_rgba(alternate, &alt_values, max_raster_pixels)?
        }
        ImageColorSpace::IccProfile(profile) => {
            let rgb = profile
                .eval_to_srgb(values)
                .ok_or_else(|| image_error("ICC profile color evaluation failed"))?;
            [rgb[0], rgb[1], rgb[2], 255]
        }
    })
}

pub(crate) fn apply_decode_to_codec_image(
    image: &mut CodecImage,
    ranges: &[DecodeRange],
) -> Result<(), DocsightError> {
    let components = usize::from(image.components);
    if ranges.len() != components {
        return Err(image_error("Decode ranges do not match the color space"));
    }
    if ranges
        .iter()
        .all(|range| range.min == 0.0 && range.max == 1.0)
    {
        return Ok(());
    }
    for pixel in image.data.chunks_exact_mut(components) {
        for (sample, range) in pixel.iter_mut().zip(ranges) {
            *sample = to_byte(range.apply(u16::from(*sample), 255));
        }
    }
    Ok(())
}

pub(crate) fn decode_stencil_mask_streaming<R: Read>(
    reader: R,
    width: u32,
    height: u32,
    range: DecodeRange,
    max_raster_pixels: u64,
) -> Result<Vec<u8>, DocsightError> {
    let inverted = DecodeRange {
        min: 1.0 - range.min,
        max: 1.0 - range.max,
    };
    decode_gray_samples_to_alpha_streaming(reader, width, height, 1, inverted, max_raster_pixels)
}

pub(crate) fn decode_jbig2_stencil_alpha(
    data: &[u8],
    globals: Option<&[u8]>,
    declared_width: u32,
    declared_height: u32,
    range: DecodeRange,
    max_raster_pixels: u64,
) -> Result<Vec<u8>, DocsightError> {
    let inverted = DecodeRange {
        min: 1.0 - range.min,
        max: 1.0 - range.max,
    };
    decode_jbig2_alpha(
        data,
        globals,
        declared_width,
        declared_height,
        inverted,
        max_raster_pixels,
    )
}

pub(crate) fn decode_ccitt_stencil_alpha(
    data: &[u8],
    settings: hayro_ccitt::DecodeSettings,
    declared_width: u32,
    declared_height: u32,
    range: DecodeRange,
    max_raster_pixels: u64,
) -> Result<Vec<u8>, DocsightError> {
    let inverted = DecodeRange {
        min: 1.0 - range.min,
        max: 1.0 - range.max,
    };
    decode_ccitt_alpha(
        data,
        settings,
        declared_width,
        declared_height,
        inverted,
        max_raster_pixels,
    )
}

pub(crate) fn scale_mask_alpha(
    mask: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>, DocsightError> {
    let expected = (src_w as usize)
        .checked_mul(src_h as usize)
        .ok_or_else(|| image_error("explicit Mask dimensions overflow"))?;
    if mask.len() != expected {
        return Err(image_error(
            "explicit Mask buffer does not match its declared dimensions",
        ));
    }
    if src_w == dst_w && src_h == dst_h {
        return Ok(mask.to_vec());
    }
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return Err(image_error("explicit Mask dimensions must be positive"));
    }
    let out_len = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .ok_or_else(|| image_error("scaled explicit Mask dimensions overflow"))?;
    let mut scaled = Vec::new();
    scaled
        .try_reserve_exact(out_len)
        .map_err(|_| image_error("scaled explicit Mask allocation failed"))?;
    let src_w_u64 = u64::from(src_w);
    let src_h_u64 = u64::from(src_h);
    let dst_w_u64 = u64::from(dst_w);
    let dst_h_u64 = u64::from(dst_h);
    for dy in 0..dst_h {
        let sy = (u64::from(dy) * src_h_u64 / dst_h_u64) as usize;
        let row_base = sy * src_w as usize;
        for dx in 0..dst_w {
            let sx = (u64::from(dx) * src_w_u64 / dst_w_u64) as usize;
            scaled.push(mask[row_base + sx]);
        }
    }
    Ok(scaled)
}

fn cmyk_to_rgb(c: f32, m: f32, y: f32, k: f32) -> [u8; 3] {
    [
        to_byte((1.0 - c) * (1.0 - k)),
        to_byte((1.0 - m) * (1.0 - k)),
        to_byte((1.0 - y) * (1.0 - k)),
    ]
}

fn lab_curve(value: f32) -> f32 {
    let delta = 6.0 / 29.0;
    if value > delta {
        value * value * value
    } else {
        3.0 * delta * delta * (value - 4.0 / 29.0)
    }
}

fn xyz_to_rgb(x: f32, y: f32, z: f32, white: [f32; 3]) -> [u8; 3] {
    let adapted_x = if white[0] > 0.0 {
        x * 1.047_811_5 / white[0]
    } else {
        x
    };
    let adapted_y = if white[1] > 0.0 { y / white[1] } else { y };
    let adapted_z = if white[2] > 0.0 {
        z * 0.918_415_5 / white[2]
    } else {
        z
    };
    let r = 3.240_454_2 * adapted_x - 1.537_138_5 * adapted_y - 0.498_531_4 * adapted_z;
    let g = -0.969_266 * adapted_x + 1.876_010_8 * adapted_y + 0.041_556 * adapted_z;
    let b = 0.055_643_4 * adapted_x - 0.204_025_9 * adapted_y + 1.057_225_2 * adapted_z;
    [
        to_byte(gamma_encode(r)),
        to_byte(gamma_encode(g)),
        to_byte(gamma_encode(b)),
    ]
}

fn gamma_encode(value: f32) -> f32 {
    let value = value.max(0.0);
    if value <= 0.003_130_8 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

pub(crate) fn to_byte(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

pub(crate) fn rgba_to_decoded(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
) -> Result<DecodedImage, DocsightError> {
    if rgba.len() != width as usize * height as usize * 4 {
        return Err(image_error(
            "RGBA buffer does not match the image dimensions",
        ));
    }
    Ok(DecodedImage {
        width,
        height,
        rgba,
    })
}

pub(crate) fn codec_to_rgba(
    image: &CodecImage,
    alpha: Option<&[u8]>,
    max_raster_pixels: u64,
) -> Result<Vec<u8>, DocsightError> {
    let limit = || image_limit_with(max_raster_pixels);
    let width = image.width;
    let height = image.height;
    let components = usize::from(image.components);
    if components == 0 || components > MAX_CHANNELS {
        return Err(image_error("codec produced an unsupported component count"));
    }
    let expected = width as usize * height as usize * components;
    if image.data.len() != expected {
        return Err(image_error(
            "codec sample count does not match the image dimensions",
        ));
    }
    let alpha = alpha.or(image.alpha.as_deref());
    if let Some(values) = alpha
        && values.len() != width as usize * height as usize
    {
        return Err(image_error(
            "alpha buffer does not match the image dimensions",
        ));
    }
    let rgba_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|value| value.checked_mul(4))
        .ok_or_else(limit)?;
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(rgba_bytes).map_err(|_| limit())?;
    for (pixel, chunk) in image.data.chunks_exact(components).enumerate() {
        let rgb = match image.color {
            CodecColor::Gray => [chunk[0], chunk[0], chunk[0]],
            CodecColor::Rgb => [chunk[0], chunk[1], chunk[2]],
            CodecColor::Cmyk => {
                let black = u16::from(255 - chunk[3]);
                let channel = |value: u8| {
                    u8::try_from(u16::from(255 - value) * black / 255)
                        .map_err(|_| image_error("CMYK channel is out of range"))
                };
                [channel(chunk[0])?, channel(chunk[1])?, channel(chunk[2])?]
            }
        };
        let alpha_value = match alpha {
            Some(values) => values
                .get(pixel)
                .copied()
                .ok_or_else(|| image_error("alpha buffer does not match the image dimensions"))?,
            None => 255,
        };
        rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], alpha_value]);
    }
    Ok(rgba)
}

pub(crate) fn decode_jpx(data: &[u8], max_raster_pixels: u64) -> Result<CodecImage, DocsightError> {
    let limit = || image_limit_with(max_raster_pixels);
    let image = hayro_jpeg2000::Image::new(data, &hayro_jpeg2000::DecodeSettings::default())
        .map_err(|error| image_error(format!("JPXDecode failed: {error}")))?;
    let width = image.width();
    let height = image.height();
    check_dimensions_with_limit(i64::from(width), i64::from(height), Some(max_raster_pixels))?;
    let color = match image.color_space() {
        hayro_jpeg2000::ColorSpace::Gray => CodecColor::Gray,
        hayro_jpeg2000::ColorSpace::RGB => CodecColor::Rgb,
        hayro_jpeg2000::ColorSpace::CMYK => CodecColor::Cmyk,
        hayro_jpeg2000::ColorSpace::Unknown { num_channels } => {
            return Err(unsupported_image(format!(
                "JPXDecode color space with {num_channels} channels"
            )));
        }
        hayro_jpeg2000::ColorSpace::Icc { num_channels, .. } => {
            return Err(unsupported_image(format!(
                "JPXDecode ICC-based color space with {num_channels} channels"
            )));
        }
    };
    let channels = usize::from(image.color_space().num_channels());
    if channels == 0 || channels > MAX_CHANNELS {
        return Err(image_error(
            "JPXDecode produced an unsupported component count",
        ));
    }
    let has_alpha = image.has_alpha();
    let mut context = hayro_jpeg2000::DecoderContext::default();
    let decoded = image
        .decode(&mut context)
        .map_err(|error| image_error(format!("JPXDecode failed: {error}")))?;
    let decoded_data = decoded.data_u8();
    let stride = channels + usize::from(has_alpha);
    let color_samples = (width as usize)
        .checked_mul(height as usize)
        .and_then(|count| count.checked_mul(channels))
        .ok_or_else(limit)?;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|count| count.checked_mul(stride))
        .ok_or_else(limit)?;
    if decoded_data.len() != expected {
        return Err(image_error(
            "JPXDecode sample count does not match the image dimensions",
        ));
    }
    let (data, alpha) = if has_alpha {
        let mut data = Vec::with_capacity(color_samples);
        let mut values = Vec::with_capacity(width as usize * height as usize);
        for pixel in decoded_data.chunks_exact(stride) {
            data.extend_from_slice(&pixel[..channels]);
            values.push(pixel[channels]);
        }
        (data, Some(values))
    } else {
        (decoded_data, None)
    };
    let components =
        u8::try_from(channels).map_err(|_| image_error("JPXDecode produced too many channels"))?;
    Ok(CodecImage {
        width,
        height,
        components,
        data,
        alpha,
        color,
    })
}

pub(crate) struct MonoRgbaParams<'a> {
    pub ranges: &'a [DecodeRange],
    pub alpha: Option<&'a [u8]>,
    pub color_key: Option<&'a [ColorKeyRange]>,
}

struct FusedMonoRgbaDecoder<'a> {
    palette: [[u8; 4]; 2],
    alpha: Option<&'a [u8]>,
    pixel_count: usize,
    limit: usize,
    max_raster_pixels: u64,
    rgba: Vec<u8>,
    overflow: bool,
}

impl<'a> FusedMonoRgbaDecoder<'a> {
    fn new(
        limit: usize,
        max_raster_pixels: u64,
        params: MonoRgbaParams<'a>,
    ) -> Result<Self, DocsightError> {
        if params.ranges.len() != 1 {
            return Err(image_error("Decode ranges do not match the color space"));
        }
        if let Some(keys) = params.color_key
            && keys.len() != 1
        {
            return Err(image_error(
                "Mask color-key ranges do not match the color space",
            ));
        }
        if let Some(values) = params.alpha
            && values.len() != limit
        {
            return Err(image_error(
                "alpha buffer does not match the image dimensions",
            ));
        }
        let color_for = |sample: u16| -> [u8; 4] {
            let value = to_byte(params.ranges[0].apply(sample, 1));
            let keyed = params
                .color_key
                .is_some_and(|keys| sample >= keys[0].min && sample <= keys[0].max);
            [value, value, value, if keyed { 0 } else { 255 }]
        };
        let rgba_bytes = limit
            .checked_mul(4)
            .ok_or_else(|| image_limit_with(max_raster_pixels))?;
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(rgba_bytes)
            .map_err(|_| image_limit_with(max_raster_pixels))?;
        Ok(Self {
            palette: [color_for(0), color_for(1)],
            alpha: params.alpha,
            pixel_count: 0,
            limit,
            max_raster_pixels,
            rgba,
            overflow: false,
        })
    }

    fn push(&mut self, white: bool, count: u64) {
        if self.overflow {
            return;
        }
        let Ok(current) = u64::try_from(self.pixel_count) else {
            self.overflow = true;
            return;
        };
        let Some(next) = current.checked_add(count) else {
            self.overflow = true;
            return;
        };
        if next > self.limit as u64 {
            self.overflow = true;
            return;
        }
        let Ok(add) = usize::try_from(count) else {
            self.overflow = true;
            return;
        };
        let base = self.palette[usize::from(white)];
        match self.alpha {
            None => {
                for _ in 0..add {
                    self.rgba.extend_from_slice(&base);
                }
            }
            Some(mask) => {
                for offset in 0..add {
                    let a = if base[3] == 0 {
                        0
                    } else {
                        mask[self.pixel_count + offset]
                    };
                    self.rgba.extend_from_slice(&[base[0], base[1], base[2], a]);
                }
            }
        }
        self.pixel_count += add;
    }

    fn finish(self, decoder_name: &str) -> Result<Vec<u8>, DocsightError> {
        if self.overflow || self.pixel_count > self.limit {
            return Err(image_limit_with(self.max_raster_pixels));
        }
        if self.pixel_count < self.limit {
            return Err(image_error(format!(
                "{decoder_name} produced fewer samples than the image declares"
            )));
        }
        Ok(self.rgba)
    }
}

impl hayro_jbig2::Decoder for FusedMonoRgbaDecoder<'_> {
    fn push_pixel(&mut self, black: bool) {
        self.push(!black, 1);
    }

    fn push_pixel_chunk(&mut self, black: bool, chunk_count: u32) {
        if let Some(count) = u64::from(chunk_count).checked_mul(8) {
            self.push(!black, count);
        } else {
            self.overflow = true;
        }
    }

    fn next_line(&mut self) {}
}

impl hayro_ccitt::Decoder for FusedMonoRgbaDecoder<'_> {
    fn push_pixels(&mut self, white: bool, count: u32) {
        self.push(white, u64::from(count));
    }

    fn next_line(&mut self) {}
}

struct FusedMonoAlphaDecoder {
    lut: [u8; 2],
    limit: usize,
    max_raster_pixels: u64,
    alpha: Vec<u8>,
    overflow: bool,
}

impl FusedMonoAlphaDecoder {
    fn new(
        limit: usize,
        max_raster_pixels: u64,
        range: DecodeRange,
    ) -> Result<Self, DocsightError> {
        let mut alpha = Vec::new();
        alpha
            .try_reserve_exact(limit)
            .map_err(|_| image_limit_with(max_raster_pixels))?;
        Ok(Self {
            lut: [to_byte(range.apply(0, 1)), to_byte(range.apply(1, 1))],
            limit,
            max_raster_pixels,
            alpha,
            overflow: false,
        })
    }

    fn push(&mut self, white: bool, count: u64) {
        if self.overflow {
            return;
        }
        let Ok(current) = u64::try_from(self.alpha.len()) else {
            self.overflow = true;
            return;
        };
        let Some(next) = current.checked_add(count) else {
            self.overflow = true;
            return;
        };
        if next > self.limit as u64 {
            self.overflow = true;
            return;
        }
        let Ok(add) = usize::try_from(count) else {
            self.overflow = true;
            return;
        };
        let value = self.lut[usize::from(white)];
        self.alpha.extend(std::iter::repeat_n(value, add));
    }

    fn finish(self, decoder_name: &str) -> Result<Vec<u8>, DocsightError> {
        if self.overflow || self.alpha.len() > self.limit {
            return Err(image_limit_with(self.max_raster_pixels));
        }
        if self.alpha.len() < self.limit {
            return Err(image_error(format!(
                "{decoder_name} produced fewer samples than the image declares"
            )));
        }
        Ok(self.alpha)
    }
}

impl hayro_jbig2::Decoder for FusedMonoAlphaDecoder {
    fn push_pixel(&mut self, black: bool) {
        self.push(!black, 1);
    }

    fn push_pixel_chunk(&mut self, black: bool, chunk_count: u32) {
        if let Some(count) = u64::from(chunk_count).checked_mul(8) {
            self.push(!black, count);
        } else {
            self.overflow = true;
        }
    }

    fn next_line(&mut self) {}
}

impl hayro_ccitt::Decoder for FusedMonoAlphaDecoder {
    fn push_pixels(&mut self, white: bool, count: u32) {
        self.push(white, u64::from(count));
    }

    fn next_line(&mut self) {}
}

#[cfg(test)]
struct GrayCollector {
    pixels: Vec<u8>,
    limit: u64,
    overflow: bool,
}

#[cfg(test)]
impl GrayCollector {
    fn new(limit: u64) -> Self {
        Self {
            pixels: Vec::new(),
            limit,
            overflow: false,
        }
    }

    fn push(&mut self, black: bool, count: u64) -> Result<(), DocsightError> {
        if self.overflow {
            return Err(image_limit());
        }
        let current = u64::try_from(self.pixels.len()).map_err(|_| {
            self.overflow = true;
            image_limit()
        })?;
        let needed = current.checked_add(count).ok_or_else(|| {
            self.overflow = true;
            image_limit()
        })?;
        if needed > self.limit {
            self.overflow = true;
            return Err(image_limit());
        }
        if count == 0 {
            return Ok(());
        }
        let additional = usize::try_from(count).map_err(|_| {
            self.overflow = true;
            image_limit()
        })?;
        let needed_usize = usize::try_from(needed).map_err(|_| {
            self.overflow = true;
            image_limit()
        })?;
        if needed_usize > self.pixels.capacity() {
            let max_cap = usize::try_from(self.limit).map_err(|_| {
                self.overflow = true;
                image_limit()
            })?;
            let doubled = self.pixels.capacity().saturating_mul(2);
            let target = doubled.max(needed_usize).min(max_cap);
            let extra = target.saturating_sub(self.pixels.len());
            self.pixels.try_reserve_exact(extra).map_err(|_| {
                self.overflow = true;
                image_limit()
            })?;
        }
        let value = if black { 0 } else { 255 };
        self.pixels.extend(std::iter::repeat_n(value, additional));
        Ok(())
    }

    fn finish(self, decoder_name: &str) -> Result<Vec<u8>, DocsightError> {
        if self.overflow {
            return Err(image_limit());
        }
        let expected = usize::try_from(self.limit).map_err(|_| image_limit())?;
        if self.pixels.len() > expected {
            return Err(image_limit());
        }
        if self.pixels.len() < expected {
            return Err(image_error(format!(
                "{decoder_name} produced fewer samples than the image declares"
            )));
        }
        Ok(self.pixels)
    }
}

#[cfg(test)]
impl hayro_jbig2::Decoder for GrayCollector {
    fn push_pixel(&mut self, black: bool) {
        if self.push(black, 1).is_err() {
            self.overflow = true;
        }
    }

    fn push_pixel_chunk(&mut self, black: bool, chunk_count: u32) {
        if self.overflow {
            return;
        }
        let Some(count) = u64::from(chunk_count).checked_mul(8) else {
            self.overflow = true;
            return;
        };
        if self.push(black, count).is_err() {
            self.overflow = true;
        }
    }

    fn next_line(&mut self) {}
}

pub(crate) fn parse_jbig2_header<'a>(
    data: &'a [u8],
    globals: Option<&'a [u8]>,
    declared_width: u32,
    declared_height: u32,
    max_raster_pixels: u64,
) -> Result<(hayro_jbig2::Image<'a>, u32, u32), DocsightError> {
    let image = hayro_jbig2::Image::new_embedded(data, globals)
        .map_err(|error| image_error(format!("JBIG2Decode failed: {error}")))?;
    let width = image.width();
    let height = image.height();
    check_dimensions_with_limit(i64::from(width), i64::from(height), Some(max_raster_pixels))?;
    if width != declared_width || height != declared_height {
        return Err(image_error(format!(
            "JBIG2Decode decodes {width}x{height}, image declares {declared_width}x{declared_height}"
        )));
    }
    Ok((image, width, height))
}

pub(crate) fn check_jbig2_header(
    data: &[u8],
    globals: Option<&[u8]>,
    declared_width: u32,
    declared_height: u32,
    max_raster_pixels: u64,
) -> Result<(), DocsightError> {
    let _ = parse_jbig2_header(
        data,
        globals,
        declared_width,
        declared_height,
        max_raster_pixels,
    )?;
    Ok(())
}

pub(crate) fn decode_jbig2_to_rgba(
    data: &[u8],
    globals: Option<&[u8]>,
    declared_width: u32,
    declared_height: u32,
    params: MonoRgbaParams<'_>,
    max_raster_pixels: u64,
) -> Result<Vec<u8>, DocsightError> {
    let limit_err = || image_limit_with(max_raster_pixels);
    let (image, width, height) = parse_jbig2_header(
        data,
        globals,
        declared_width,
        declared_height,
        max_raster_pixels,
    )?;
    let limit_u64 = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(limit_err)?;
    let limit = usize::try_from(limit_u64).map_err(|_| limit_err())?;
    let mut decoder = FusedMonoRgbaDecoder::new(limit, max_raster_pixels, params)?;
    let decode_result = image.decode(&mut decoder);
    if decoder.overflow {
        return Err(limit_err());
    }
    decode_result.map_err(|error| image_error(format!("JBIG2Decode failed: {error}")))?;
    decoder.finish("JBIG2Decode")
}

pub(crate) fn decode_jbig2_alpha(
    data: &[u8],
    globals: Option<&[u8]>,
    declared_width: u32,
    declared_height: u32,
    range: DecodeRange,
    max_raster_pixels: u64,
) -> Result<Vec<u8>, DocsightError> {
    let limit_err = || image_limit_with(max_raster_pixels);
    let (image, width, height) = parse_jbig2_header(
        data,
        globals,
        declared_width,
        declared_height,
        max_raster_pixels,
    )?;
    let limit_u64 = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(limit_err)?;
    let limit = usize::try_from(limit_u64).map_err(|_| limit_err())?;
    let mut decoder = FusedMonoAlphaDecoder::new(limit, max_raster_pixels, range)?;
    let decode_result = image.decode(&mut decoder);
    if decoder.overflow {
        return Err(limit_err());
    }
    decode_result.map_err(|error| image_error(format!("JBIG2Decode failed: {error}")))?;
    decoder.finish("JBIG2Decode")
}

#[cfg(test)]
impl hayro_ccitt::Decoder for GrayCollector {
    fn push_pixels(&mut self, white: bool, count: u32) {
        if self.push(!white, u64::from(count)).is_err() {
            self.overflow = true;
        }
    }

    fn next_line(&mut self) {}
}

pub(crate) fn decode_ccitt_to_rgba(
    data: &[u8],
    settings: hayro_ccitt::DecodeSettings,
    declared_width: u32,
    declared_height: u32,
    params: MonoRgbaParams<'_>,
    max_raster_pixels: u64,
) -> Result<Vec<u8>, DocsightError> {
    let limit_err = || image_limit_with(max_raster_pixels);
    let width = settings.columns;
    let height = settings.rows;
    check_dimensions_with_limit(i64::from(width), i64::from(height), Some(max_raster_pixels))?;
    if width != declared_width || height != declared_height {
        return Err(image_error(format!(
            "CCITTFaxDecode decodes {width}x{height}, image declares {declared_width}x{declared_height}"
        )));
    }
    let limit_u64 = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(limit_err)?;
    let limit = usize::try_from(limit_u64).map_err(|_| limit_err())?;
    let mut decoder = FusedMonoRgbaDecoder::new(limit, max_raster_pixels, params)?;
    let mut context = hayro_ccitt::DecoderContext::new(settings);
    let decode_result = hayro_ccitt::decode(data, &mut decoder, &mut context);
    if decoder.overflow {
        return Err(limit_err());
    }
    decode_result.map_err(|error| image_error(format!("CCITTFaxDecode failed: {error}")))?;
    decoder.finish("CCITTFaxDecode")
}

pub(crate) fn decode_ccitt_alpha(
    data: &[u8],
    settings: hayro_ccitt::DecodeSettings,
    declared_width: u32,
    declared_height: u32,
    range: DecodeRange,
    max_raster_pixels: u64,
) -> Result<Vec<u8>, DocsightError> {
    let limit_err = || image_limit_with(max_raster_pixels);
    let width = settings.columns;
    let height = settings.rows;
    check_dimensions_with_limit(i64::from(width), i64::from(height), Some(max_raster_pixels))?;
    if width != declared_width || height != declared_height {
        return Err(image_error(format!(
            "CCITTFaxDecode decodes {width}x{height}, image declares {declared_width}x{declared_height}"
        )));
    }
    let limit_u64 = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(limit_err)?;
    let limit = usize::try_from(limit_u64).map_err(|_| limit_err())?;
    let mut decoder = FusedMonoAlphaDecoder::new(limit, max_raster_pixels, range)?;
    let mut context = hayro_ccitt::DecoderContext::new(settings);
    let decode_result = hayro_ccitt::decode(data, &mut decoder, &mut context);
    if decoder.overflow {
        return Err(limit_err());
    }
    decode_result.map_err(|error| image_error(format!("CCITTFaxDecode failed: {error}")))?;
    decoder.finish("CCITTFaxDecode")
}

#[cfg(test)]
mod tests {
    use super::{
        CodecColor, CodecImage, DecodeRange, GrayCollector, ImageColorSpace, SampleRender,
        codec_to_rgba, default_decode_ranges, rgba_from_samples,
    };
    use docsight_core::DocsightError;
    use hayro_ccitt::Decoder as CcittDecoder;
    use hayro_jbig2::Decoder as Jbig2Decoder;

    #[test]
    fn codec_images_reject_short_and_long_alpha_buffers() {
        let mut image = CodecImage {
            width: 1,
            height: 1,
            components: 3,
            data: vec![255, 0, 0],
            alpha: None,
            color: CodecColor::Rgb,
        };
        for alpha in [vec![], vec![0, 255]] {
            assert!(matches!(
                codec_to_rgba(&image, Some(&alpha), crate::raster::MAX_RASTER_PIXELS),
                Err(DocsightError::MalformedDocument { .. })
            ));
            image.alpha = Some(alpha);
            assert!(matches!(
                codec_to_rgba(&image, None, crate::raster::MAX_RASTER_PIXELS),
                Err(DocsightError::MalformedDocument { .. })
            ));
            image.alpha = None;
        }
    }

    #[test]
    fn indexed_palettes_match_direct_conversion_for_every_base_space() -> Result<(), DocsightError>
    {
        let white = [0.950_47, 1.0, 1.088_83];
        for base in [
            ImageColorSpace::Gray,
            ImageColorSpace::Rgb,
            ImageColorSpace::Cmyk,
            ImageColorSpace::CalGray { white, gamma: 2.2 },
            ImageColorSpace::CalRgb {
                white,
                gamma: [2.2, 1.8, 2.0],
                matrix: [
                    0.412_456_4,
                    0.212_672_9,
                    0.019_333_9,
                    0.357_576_1,
                    0.715_152_2,
                    0.119_192,
                    0.180_437_5,
                    0.072_175,
                    0.950_304_1,
                ],
            },
            ImageColorSpace::Lab {
                white,
                range: [-128.0, 127.0, -128.0, 127.0],
            },
        ] {
            let table: Vec<u8> = [0, 64, 128, 255]
                .into_iter()
                .flat_map(|value| std::iter::repeat_n(value, base.components()))
                .collect();
            let samples: Vec<u16> = table.iter().copied().map(u16::from).collect();
            let direct = rgba_from_samples(SampleRender {
                width: 4,
                height: 1,
                samples: &samples,
                bits: 8,
                space: &base,
                ranges: &default_decode_ranges(base.components()),
                alpha: None,
                color_key: None,
            })?;
            let indexed = ImageColorSpace::Indexed {
                base: Box::new(base),
                high: 3,
                table,
            };
            let actual = rgba_from_samples(SampleRender {
                width: 4,
                height: 1,
                samples: &[0, 1, 2, 3],
                bits: 8,
                space: &indexed,
                ranges: &[DecodeRange {
                    min: 0.0,
                    max: 255.0,
                }],
                alpha: None,
                color_key: None,
            })?;
            assert_eq!(actual, direct, "{indexed:?}");
        }
        Ok(())
    }

    #[test]
    fn repeated_rgb_pixels_keep_every_channel_and_alpha() -> Result<(), DocsightError> {
        let samples = [0, 64, 255, 255, 128, 0].repeat(4096);
        let alpha = [255, 128].repeat(4096);
        let actual = rgba_from_samples(SampleRender {
            width: 128,
            height: 64,
            samples: &samples,
            bits: 8,
            space: &ImageColorSpace::Rgb,
            ranges: &default_decode_ranges(3),
            alpha: Some(&alpha),
            color_key: None,
        })?;
        assert_eq!(actual, [0, 64, 255, 255, 255, 128, 0, 128].repeat(4096));
        Ok(())
    }

    #[test]
    fn jbig2_push_pixel_stops_at_limit() -> Result<(), DocsightError> {
        let mut exact = GrayCollector::new(4);
        for index in 0..4 {
            Jbig2Decoder::push_pixel(&mut exact, index % 2 == 0);
        }
        assert!(exact.pixels.capacity() <= 4);
        assert_eq!(exact.finish("JBIG2Decode")?, vec![0, 255, 0, 255]);

        let mut collector = GrayCollector::new(4);
        for _ in 0..4 {
            Jbig2Decoder::push_pixel(&mut collector, true);
        }
        assert_eq!(collector.pixels.len(), 4);
        Jbig2Decoder::push_pixel(&mut collector, false);
        assert_eq!(collector.pixels.len(), 4);
        assert!(collector.pixels.capacity() <= 4);
        assert!(matches!(
            collector.finish("JBIG2Decode"),
            Err(DocsightError::ResourceLimit { .. })
        ));
        Ok(())
    }

    #[test]
    fn jbig2_push_pixel_chunk_stops_at_limit() -> Result<(), DocsightError> {
        let mut exact = GrayCollector::new(8);
        Jbig2Decoder::push_pixel_chunk(&mut exact, true, 1);
        assert!(exact.pixels.capacity() <= 8);
        assert_eq!(exact.finish("JBIG2Decode")?, vec![0; 8]);

        let mut collector = GrayCollector::new(8);
        Jbig2Decoder::push_pixel_chunk(&mut collector, true, 1);
        assert_eq!(collector.pixels.len(), 8);
        Jbig2Decoder::push_pixel_chunk(&mut collector, false, 1);
        assert_eq!(collector.pixels.len(), 8);
        assert!(collector.pixels.capacity() <= 8);
        assert!(matches!(
            collector.finish("JBIG2Decode"),
            Err(DocsightError::ResourceLimit { .. })
        ));
        Ok(())
    }

    #[test]
    fn jbig2_push_pixel_chunk_rejects_huge_counts_without_allocating() {
        for chunk_count in [0x2000_0000_u32, u32::MAX] {
            let mut collector = GrayCollector::new(16);
            Jbig2Decoder::push_pixel_chunk(&mut collector, true, chunk_count);
            assert_eq!(collector.pixels.len(), 0);
            assert_eq!(collector.pixels.capacity(), 0);
            assert!(matches!(
                collector.finish("JBIG2Decode"),
                Err(DocsightError::ResourceLimit { .. })
            ));
        }
    }

    #[test]
    fn gray_collector_zero_limit_and_exact_capacity_bounds() -> Result<(), DocsightError> {
        let mut zero_ok = GrayCollector::new(0);
        Jbig2Decoder::push_pixel_chunk(&mut zero_ok, true, 0);
        CcittDecoder::push_pixels(&mut zero_ok, true, 0);
        assert_eq!(zero_ok.finish("JBIG2Decode")?, Vec::<u8>::new());

        let mut zero_pixel = GrayCollector::new(0);
        Jbig2Decoder::push_pixel(&mut zero_pixel, false);
        assert_eq!(zero_pixel.pixels.capacity(), 0);
        assert!(matches!(
            zero_pixel.finish("JBIG2Decode"),
            Err(DocsightError::ResourceLimit { .. })
        ));

        let mut zero_chunk = GrayCollector::new(0);
        Jbig2Decoder::push_pixel_chunk(&mut zero_chunk, false, 1);
        assert_eq!(zero_chunk.pixels.capacity(), 0);
        assert!(matches!(
            zero_chunk.finish("JBIG2Decode"),
            Err(DocsightError::ResourceLimit { .. })
        ));

        let mut zero_ccitt = GrayCollector::new(0);
        CcittDecoder::push_pixels(&mut zero_ccitt, false, 1);
        assert_eq!(zero_ccitt.pixels.capacity(), 0);
        assert!(matches!(
            zero_ccitt.finish("CCITTFaxDecode"),
            Err(DocsightError::ResourceLimit { .. })
        ));

        let mut capped = GrayCollector::new(10);
        for _ in 0..10 {
            Jbig2Decoder::push_pixel(&mut capped, false);
            assert!(capped.pixels.capacity() <= 10);
        }
        assert_eq!(capped.finish("JBIG2Decode")?.len(), 10);
        Ok(())
    }

    #[test]
    fn gray_collector_push_rejects_u64_max_overflow() -> Result<(), DocsightError> {
        let mut collector = GrayCollector::new(4);
        collector.push(false, 1)?;
        assert!(matches!(
            collector.push(true, u64::MAX),
            Err(DocsightError::ResourceLimit { .. })
        ));
        assert_eq!(collector.pixels.len(), 1);
        assert!(matches!(
            collector.finish("CCITTFaxDecode"),
            Err(DocsightError::ResourceLimit { .. })
        ));
        Ok(())
    }

    #[test]
    fn ccitt_push_pixels_overflow_blocks_subsequent_runs() -> Result<(), DocsightError> {
        let mut exact = GrayCollector::new(4);
        CcittDecoder::push_pixels(&mut exact, true, 2);
        CcittDecoder::push_pixels(&mut exact, false, 2);
        assert_eq!(exact.finish("CCITTFaxDecode")?, vec![255, 255, 0, 0]);

        let mut collector = GrayCollector::new(4);
        CcittDecoder::push_pixels(&mut collector, true, 5);
        CcittDecoder::push_pixels(&mut collector, false, 4);
        assert_eq!(collector.pixels.len(), 0);
        assert_eq!(collector.pixels.capacity(), 0);
        assert!(matches!(
            collector.finish("CCITTFaxDecode"),
            Err(DocsightError::ResourceLimit { .. })
        ));

        let mut boundary_plus_one = GrayCollector::new(4);
        CcittDecoder::push_pixels(&mut boundary_plus_one, true, 4);
        CcittDecoder::push_pixels(&mut boundary_plus_one, false, 1);
        assert_eq!(boundary_plus_one.pixels.len(), 4);
        assert!(matches!(
            boundary_plus_one.finish("CCITTFaxDecode"),
            Err(DocsightError::ResourceLimit { .. })
        ));
        Ok(())
    }

    #[test]
    fn gray_collector_finish_rejects_short_and_long_buffers() {
        let mut short = GrayCollector::new(4);
        Jbig2Decoder::push_pixel(&mut short, true);
        assert!(matches!(
            short.finish("JBIG2Decode"),
            Err(DocsightError::MalformedDocument { .. })
        ));

        let long = GrayCollector {
            pixels: vec![0; 5],
            limit: 4,
            overflow: false,
        };
        assert!(matches!(
            long.finish("CCITTFaxDecode"),
            Err(DocsightError::ResourceLimit { .. })
        ));
    }

    #[test]
    fn fused_streaming_decoders_match_reference_and_respect_raised_pixel_limit()
    -> Result<(), DocsightError> {
        let cmyk_raw = vec![
            0, 255, 255, 0, 255, 0, 255, 64, 10, 20, 30, 40, 0, 0, 0, 255,
        ];
        let cmyk_samples = super::unpack_samples(&cmyk_raw, 2, 2, 8, 4, 4)?;
        let expected_cmyk = rgba_from_samples(SampleRender {
            width: 2,
            height: 2,
            samples: &cmyk_samples,
            bits: 8,
            space: &ImageColorSpace::Cmyk,
            ranges: &default_decode_ranges(4),
            alpha: None,
            color_key: None,
        })?;
        let actual_cmyk = super::decode_samples_to_rgba_streaming(
            std::io::Cursor::new(&cmyk_raw),
            super::SampleStreamSpec {
                width: 2,
                height: 2,
                bits: 8,
                space: &ImageColorSpace::Cmyk,
                ranges: &default_decode_ranges(4),
                alpha: None,
                color_key: None,
                max_raster_pixels: 4,
            },
        )?;
        assert_eq!(actual_cmyk, expected_cmyk);

        let gray_raw = vec![0b1010_0000_u8, 0b0101_0000_u8];
        let gray_alpha = [10_u8, 20, 30, 40, 50, 60, 70, 80];
        let gray_samples = super::unpack_samples(&gray_raw, 4, 2, 1, 1, 8)?;
        let expected_gray = rgba_from_samples(SampleRender {
            width: 4,
            height: 2,
            samples: &gray_samples,
            bits: 1,
            space: &ImageColorSpace::Gray,
            ranges: &default_decode_ranges(1),
            alpha: Some(&gray_alpha),
            color_key: None,
        })?;
        let actual_gray = super::decode_samples_to_rgba_streaming(
            std::io::Cursor::new(&gray_raw),
            super::SampleStreamSpec {
                width: 4,
                height: 2,
                bits: 1,
                space: &ImageColorSpace::Gray,
                ranges: &default_decode_ranges(1),
                alpha: Some(&gray_alpha),
                color_key: None,
                max_raster_pixels: 8,
            },
        )?;
        assert_eq!(actual_gray, expected_gray);

        let alpha_out = super::decode_gray_samples_to_alpha_streaming(
            std::io::Cursor::new(&[0b1100_0000_u8, 0b0011_0000_u8]),
            4,
            2,
            1,
            DecodeRange { min: 0.0, max: 1.0 },
            8,
        )?;
        assert_eq!(alpha_out, vec![255, 255, 0, 0, 0, 0, 255, 255]);

        let mono_ranges = default_decode_ranges(1);
        let mut mono = super::FusedMonoRgbaDecoder::new(
            4,
            4,
            super::MonoRgbaParams {
                ranges: &mono_ranges,
                alpha: Some(&[100, 150, 200, 250]),
                color_key: Some(&[super::ColorKeyRange { min: 0, max: 0 }]),
            },
        )?;
        CcittDecoder::push_pixels(&mut mono, false, 1);
        CcittDecoder::push_pixels(&mut mono, true, 3);
        let mono_rgba = mono.finish("CCITTFaxDecode")?;
        assert_eq!(
            mono_rgba,
            vec![
                0, 0, 0, 0, 255, 255, 255, 150, 255, 255, 255, 200, 255, 255, 255, 250,
            ]
        );

        let raised = 30_000_000_u64;
        assert_eq!(
            super::check_dimensions_with_limit(6000, 5000, Some(raised))?,
            (6000, 5000)
        );
        assert!(matches!(
            super::decode_ccitt_to_rgba(
                &[],
                hayro_ccitt::DecodeSettings {
                    columns: 6000,
                    rows: 5000,
                    end_of_block: true,
                    end_of_line: false,
                    rows_are_byte_aligned: false,
                    encoding: hayro_ccitt::EncodingMode::Group4,
                    invert_black: false,
                },
                6000,
                5000,
                super::MonoRgbaParams {
                    ranges: &default_decode_ranges(1),
                    alpha: None,
                    color_key: None,
                },
                raised - 1,
            ),
            Err(DocsightError::ResourceLimit { limit, .. }) if limit == raised - 1
        ));
        Ok(())
    }
}
