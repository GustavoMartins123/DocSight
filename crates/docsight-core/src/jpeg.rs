use crate::{DecodedImage, DocsightError};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

pub const MAX_JPEG_SCANS: usize = 100;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedGrayImage {
    pub width: u32,
    pub height: u32,
    pub luma: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JpegRawColor {
    Gray,
    Rgb,
    Cmyk,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedJpegRaw {
    pub width: u32,
    pub height: u32,
    pub color: JpegRawColor,
    pub samples: Vec<u8>,
}

pub fn decode_jpeg(bytes: &[u8]) -> Result<DecodedImage, DocsightError> {
    decode_jpeg_with_limit(bytes, None)
}

pub fn decode_jpeg_with_limit(
    bytes: &[u8],
    max_pixels: Option<u64>,
) -> Result<DecodedImage, DocsightError> {
    let (width, height, rgba) = decode_jpeg_colorspace(bytes, ColorSpace::RGBA, 4, max_pixels)?;
    Ok(DecodedImage {
        width,
        height,
        rgba,
    })
}

pub fn decode_jpeg_luma_with_limit(
    bytes: &[u8],
    max_pixels: Option<u64>,
) -> Result<DecodedGrayImage, DocsightError> {
    let (width, height, luma) = decode_jpeg_colorspace(bytes, ColorSpace::Luma, 1, max_pixels)?;
    Ok(DecodedGrayImage {
        width,
        height,
        luma,
    })
}

pub fn decode_jpeg_raw_with_limit(
    bytes: &[u8],
    max_pixels: Option<u64>,
) -> Result<DecodedJpegRaw, DocsightError> {
    if !bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Err(malformed_image("data does not start with a JPEG signature"));
    }
    let maximum_dimension = max_pixels
        .map(|limit| usize::try_from(limit).unwrap_or(usize::MAX))
        .unwrap_or(usize::MAX);
    let options = DecoderOptions::new_safe()
        .set_use_unsafe(false)
        .set_strict_mode(true)
        .set_max_width(maximum_dimension)
        .set_max_height(maximum_dimension)
        .jpeg_set_max_scans(MAX_JPEG_SCANS);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder
        .decode_headers()
        .map_err(|error| malformed_image(error.to_string()))?;
    let (width, height) = decoder
        .dimensions()
        .ok_or_else(|| malformed_image("decoded headers have no dimensions"))?;
    let input_color = decoder
        .input_colorspace()
        .ok_or_else(|| malformed_image("decoded headers have no colorspace"))?;
    let (out_color, raw_color, channels) = match input_color {
        ColorSpace::Luma | ColorSpace::LumaA => (ColorSpace::Luma, JpegRawColor::Gray, 1),
        ColorSpace::CMYK | ColorSpace::YCCK => (ColorSpace::CMYK, JpegRawColor::Cmyk, 4),
        _ => (ColorSpace::RGB, JpegRawColor::Rgb, 3),
    };
    let (width, height, expected_bytes) =
        validated_dimensions(width, height, channels, max_pixels)?;
    let options = DecoderOptions::new_safe()
        .set_use_unsafe(false)
        .set_strict_mode(true)
        .set_max_width(maximum_dimension)
        .set_max_height(maximum_dimension)
        .jpeg_set_max_scans(MAX_JPEG_SCANS)
        .jpeg_set_out_colorspace(out_color);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder
        .decode_headers()
        .map_err(|error| malformed_image(error.to_string()))?;
    let samples = decoder
        .decode()
        .map_err(|error| malformed_image(error.to_string()))?;
    if samples.len() != expected_bytes {
        return Err(malformed_image(
            "decoded pixels do not match the declared dimensions",
        ));
    }
    Ok(DecodedJpegRaw {
        width,
        height,
        color: raw_color,
        samples,
    })
}

fn decode_jpeg_colorspace(
    bytes: &[u8],
    colorspace: ColorSpace,
    channels: usize,
    max_pixels: Option<u64>,
) -> Result<(u32, u32, Vec<u8>), DocsightError> {
    if !bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Err(malformed_image("data does not start with a JPEG signature"));
    }
    let maximum_dimension = max_pixels
        .map(|limit| usize::try_from(limit).unwrap_or(usize::MAX))
        .unwrap_or(usize::MAX);
    let options = DecoderOptions::new_safe()
        .set_use_unsafe(false)
        .set_strict_mode(true)
        .set_max_width(maximum_dimension)
        .set_max_height(maximum_dimension)
        .jpeg_set_max_scans(MAX_JPEG_SCANS)
        .jpeg_set_out_colorspace(colorspace);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder
        .decode_headers()
        .map_err(|error| malformed_image(error.to_string()))?;
    let (width, height) = decoder
        .dimensions()
        .ok_or_else(|| malformed_image("decoded headers have no dimensions"))?;
    let (width, height, expected_bytes) =
        validated_dimensions(width, height, channels, max_pixels)?;
    let pixels = decoder
        .decode()
        .map_err(|error| malformed_image(error.to_string()))?;
    if pixels.len() != expected_bytes {
        return Err(malformed_image(
            "decoded pixels do not match the declared dimensions",
        ));
    }
    Ok((width, height, pixels))
}

fn validated_dimensions(
    width: usize,
    height: usize,
    channels: usize,
    max_pixels: Option<u64>,
) -> Result<(u32, u32, usize), DocsightError> {
    let limit_for_error = max_pixels.unwrap_or(u64::MAX);
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| image_limit(limit_for_error))?;
    let pixels_u64 = u64::try_from(pixels).map_err(|_| image_limit(limit_for_error))?;
    if let Some(limit) = max_pixels
        && pixels_u64 > limit
    {
        return Err(image_limit(limit));
    }
    let expected_bytes = pixels
        .checked_mul(channels)
        .ok_or_else(|| image_limit(limit_for_error))?;
    Ok((
        u32::try_from(width).map_err(|_| image_limit(limit_for_error))?,
        u32::try_from(height).map_err(|_| image_limit(limit_for_error))?,
        expected_bytes,
    ))
}

fn malformed_image(message: impl Into<String>) -> DocsightError {
    DocsightError::MalformedDocument {
        message: format!("embedded JPEG image is malformed: {}", message.into()),
    }
}

fn image_limit(limit: u64) -> DocsightError {
    DocsightError::ResourceLimit {
        resource: "JPEG pixels".to_owned(),
        limit,
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_jpeg, decode_jpeg_with_limit, validated_dimensions};
    use crate::{DocsightError, MAX_IMAGE_PIXELS};

    #[test]
    fn rejects_non_jpeg_and_enforces_optional_dimension_limit() {
        assert!(matches!(
            decode_jpeg(b"not a jpeg"),
            Err(DocsightError::MalformedDocument { .. })
        ));
        assert!(matches!(
            decode_jpeg_with_limit(b"not a jpeg", Some(100)),
            Err(DocsightError::MalformedDocument { .. })
        ));

        assert!(validated_dimensions(8_000, 5_000, 4, Some(MAX_IMAGE_PIXELS)).is_ok());
        assert!(validated_dimensions(8_000, 5_001, 4, None).is_ok());
        assert!(validated_dimensions(8_000, 5_001, 1, None).is_ok());
        let result = validated_dimensions(8_000, 5_001, 4, Some(MAX_IMAGE_PIXELS));
        assert!(
            matches!(
                &result,
                Err(DocsightError::ResourceLimit {
                    resource,
                    limit: MAX_IMAGE_PIXELS
                }) if resource == "JPEG pixels"
            ),
            "{result:?}"
        );
    }
}
