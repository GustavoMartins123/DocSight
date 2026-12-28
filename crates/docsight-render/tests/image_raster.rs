use docsight_core::{DocsightError, DocumentSource, decode_png, encode_png};
use docsight_render::{RenderRequest, RenderTarget, render_document};
use std::io::{Cursor, Read, Write};
use std::path::PathBuf;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

fn test_jpeg() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let specification = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("Projeto_DOCSIGHT_Especificacao.docx");
    let mut archive = ZipArchive::new(std::fs::File::open(specification)?)?;
    let mut part = archive.by_name("docProps/thumbnail.jpeg")?;
    let mut bytes = Vec::new();
    part.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn package_with_image(name: &str, bytes: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let document = format!(
        r#"<w:document xmlns:w="{W_NS}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body><w:p><w:r><w:drawing><wp:inline xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"><wp:extent cx="1270000" cy="635000"/><a:graphic xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:graphicData><pic:pic xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:blipFill><a:blip r:embed="rId9"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:body></w:document>"#
    );
    let rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId9" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/{name}"/></Relationships>"#
    );
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default();
    writer.start_file("[Content_Types].xml", options)?;
    writer.write_all(br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#)?;
    writer.start_file("word/document.xml", options)?;
    writer.write_all(document.as_bytes())?;
    writer.start_file("word/_rels/document.xml.rels", options)?;
    writer.write_all(rels.as_bytes())?;
    writer.start_file(format!("word/media/{name}"), options)?;
    writer.write_all(bytes)?;
    Ok(writer.finish()?.into_inner())
}

fn render_page(bytes: Vec<u8>) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let source = DocumentSource::from_bytes(bytes)?;
    let rendered = render_document(
        &source,
        &RenderRequest {
            target: RenderTarget::Page { page: 1 },
            dpi: 72,
        },
    )?;
    Ok(rendered.png().to_vec())
}

fn colour_share(png: &[u8], colour: [u8; 3]) -> Result<f32, DocsightError> {
    let image = decode_png(png)?;
    let total = image.rgba.len() / 4;
    let matching = image
        .rgba
        .chunks_exact(4)
        .filter(|pixel| pixel[0] == colour[0] && pixel[1] == colour[1] && pixel[2] == colour[2])
        .count();
    Ok(matching as f32 / total as f32)
}

fn max_channel_difference(left: &[u8], right: &[u8]) -> Result<u8, DocsightError> {
    let left = decode_png(left)?;
    let right = decode_png(right)?;
    if left.width != right.width || left.height != right.height {
        return Ok(u8::MAX);
    }
    Ok(left
        .rgba
        .iter()
        .zip(right.rgba.iter())
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0))
}

#[test]
fn draws_an_embedded_png_into_the_figure_box() -> Result<(), Box<dyn std::error::Error>> {
    let image = encode_png(2, 2, &[0, 128, 255, 0, 128, 255, 0, 128, 255, 0, 128, 255])?;
    let png = render_page(package_with_image("solid.png", &image)?)?;

    let share = colour_share(&png, [0, 128, 255])?;
    let expected = (100.0 * 50.0) / (612.0 * 792.0);
    assert!(
        (share - expected).abs() < expected * 0.15,
        "a 100x50pt figure on a Letter page must cover about {expected} of it, got {share}"
    );
    Ok(())
}

#[test]
fn decodes_an_embedded_jpeg_deterministically() -> Result<(), Box<dyn std::error::Error>> {
    let jpeg = test_jpeg()?;
    let decoded = docsight_core::decode_jpeg(&jpeg)?;
    assert!(decoded.width > 0);
    assert!(decoded.height > 0);
    let width = usize::try_from(decoded.width)?;
    let height = usize::try_from(decoded.height)?;
    assert_eq!(
        decoded.rgba.len(),
        width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or("decoded image size overflow")?
    );

    let package = package_with_image("thumbnail.jpg", &jpeg)?;
    let source = DocumentSource::from_bytes(package.clone())?;
    let request = RenderRequest {
        target: RenderTarget::Page { page: 1 },
        dpi: 72,
    };
    let first = render_document(&source, &request)?;
    let second = render_document(&DocumentSource::from_bytes(package)?, &request)?;

    assert!(
        !first
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_IMAGE_RASTER_UNAVAILABLE")
    );
    assert_eq!(first.png(), second.png());
    Ok(())
}

#[test]
fn a_malformed_jpeg_fails_without_replacement_pixels() -> Result<(), Box<dyn std::error::Error>> {
    let source =
        DocumentSource::from_bytes(package_with_image("broken.jpg", &[0xff, 0xd8, 0xff, 0xe0])?)?;
    let result = render_document(
        &source,
        &RenderRequest {
            target: RenderTarget::Page { page: 1 },
            dpi: 72,
        },
    );

    assert!(
        result.is_err(),
        "invalid image data must not produce a rendered artifact"
    );

    Ok(())
}

#[test]
fn rendering_the_same_image_twice_is_byte_identical() -> Result<(), Box<dyn std::error::Error>> {
    let image = encode_png(
        4,
        4,
        &(0..48).map(|value| (value * 5) as u8).collect::<Vec<u8>>(),
    )?;
    let package = package_with_image("noise.png", &image)?;
    let first = render_page(package.clone())?;
    let second = render_page(package)?;

    assert_eq!(first, second);
    assert_eq!(max_channel_difference(&first, &second)?, 0);
    Ok(())
}

#[test]
fn an_undecodable_image_fails_without_replacement_pixels() -> Result<(), Box<dyn std::error::Error>>
{
    let mut broken = encode_png(2, 2, &[7_u8; 12])?;
    let length = broken.len();
    broken[length - 20] ^= 0xFF;
    let source = DocumentSource::from_bytes(package_with_image("broken.png", &broken)?)?;
    let result = render_document(
        &source,
        &RenderRequest {
            target: RenderTarget::Page { page: 1 },
            dpi: 72,
        },
    );

    assert!(
        result.is_err(),
        "invalid image data must not produce a rendered artifact"
    );

    Ok(())
}

#[test]
fn identical_documents_render_within_the_declared_tolerance()
-> Result<(), Box<dyn std::error::Error>> {
    const TOLERANCE: u8 = 0;
    let image = encode_png(3, 3, &[200_u8; 27])?;
    let package = package_with_image("flat.png", &image)?;
    let first = render_page(package.clone())?;
    let second = render_page(package)?;
    let difference = max_channel_difference(&first, &second)?;

    assert!(
        difference == TOLERANCE,
        "repeated renders of the same document must stay within {TOLERANCE} per channel, saw {difference}"
    );
    Ok(())
}

fn build_png_chunk(chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + data.len());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut crc = 0xffff_ffff_u32;
    for &byte in chunk_type.iter().chain(data.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
    out
}

fn zlib_store(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 11);
    out.extend_from_slice(&[0x78, 0x01, 0x01]);
    let len = raw.len() as u16;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(raw);
    let mut s1 = 1_u32;
    let mut s2 = 0_u32;
    for &byte in raw {
        s1 = (s1 + u32::from(byte)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    out.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());
    out
}

fn encode_custom_png(
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
    interlace: u8,
    raw_scanlines: &[u8],
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(bit_depth);
    ihdr.push(color_type);
    ihdr.push(0);
    ihdr.push(0);
    ihdr.push(interlace);
    let compressed = zlib_store(raw_scanlines);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend_from_slice(&build_png_chunk(b"IHDR", &ihdr));
    png.extend_from_slice(&build_png_chunk(b"IDAT", &compressed));
    png.extend_from_slice(&build_png_chunk(b"IEND", &[]));
    Ok(png)
}

#[test]
fn renders_16bit_and_adam7_interlaced_png_figures_end_to_end()
-> Result<(), Box<dyn std::error::Error>> {
    let rgb16_row: [u8; 13] = [
        0, 0x00, 0x00, 0x80, 0x00, 0xff, 0xff, 0x00, 0x00, 0x80, 0x00, 0xff, 0xff,
    ];
    let mut rgb16_raw = Vec::with_capacity(26);
    rgb16_raw.extend_from_slice(&rgb16_row);
    rgb16_raw.extend_from_slice(&rgb16_row);
    let png16 = encode_custom_png(2, 2, 16, 2, 0, &rgb16_raw)?;
    let rendered16 = render_document(
        &DocumentSource::from_bytes(package_with_image("rgb16.png", &png16)?)?,
        &RenderRequest {
            target: RenderTarget::Page { page: 1 },
            dpi: 72,
        },
    )?;
    assert!(
        !rendered16
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_IMAGE_RASTER_UNAVAILABLE")
    );
    let share16 = colour_share(rendered16.png(), [0, 128, 255])?;
    let expected = (100.0 * 50.0) / (612.0 * 792.0);
    assert!(
        (share16 - expected).abs() < expected * 0.15,
        "16-bit PNG share {share16} differed from expected {expected}"
    );

    let mut adam7_raw = Vec::new();
    adam7_raw.extend_from_slice(&[0, 0, 128, 255]);
    adam7_raw.extend_from_slice(&[0, 0, 128, 255]);
    adam7_raw.extend_from_slice(&[0, 0, 128, 255, 0, 128, 255]);
    let png_adam7 = encode_custom_png(2, 2, 8, 2, 1, &adam7_raw)?;
    let rendered_adam7 = render_document(
        &DocumentSource::from_bytes(package_with_image("adam7.png", &png_adam7)?)?,
        &RenderRequest {
            target: RenderTarget::Page { page: 1 },
            dpi: 72,
        },
    )?;
    assert!(
        !rendered_adam7
            .warnings
            .iter()
            .any(|warning| warning.code == "DOCX_IMAGE_RASTER_UNAVAILABLE")
    );
    assert_eq!(rendered_adam7.png(), rendered16.png());
    Ok(())
}

#[test]
fn upscaled_two_tone_png_produces_smooth_filtered_gradient()
-> Result<(), Box<dyn std::error::Error>> {
    let image = encode_png(2, 1, &[0, 0, 0, 255, 255, 255])?;
    let rendered = render_page(package_with_image("gradient.png", &image)?)?;
    let decoded = decode_png(&rendered)?;
    let midtones = decoded
        .rgba
        .chunks_exact(4)
        .filter(|pixel| {
            pixel[0] == pixel[1] && pixel[1] == pixel[2] && pixel[0] > 10 && pixel[0] < 245
        })
        .count();
    assert!(
        midtones > 100,
        "filtered upscale must interpolate intermediate gray levels, found only {midtones}"
    );
    Ok(())
}
