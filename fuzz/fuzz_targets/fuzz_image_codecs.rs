#![no_main]

use docsight_core::{
    DocumentSource, ResourceBudget, decode_jpeg_luma_with_limit, decode_jpeg_raw_with_limit,
    decode_jpeg_with_limit, decode_png_with_limits,
};
use docsight_pdf::{PdfDocument, stream_probe};
use libfuzzer_sys::fuzz_target;

mod support;

const MAX_PIXELS: u64 = 1_048_576;
const MAX_RAW_BYTES: u64 = 4 * 1024 * 1024;
const INLINE_FILTERS: [&str; 6] = ["Fl", "LZW", "A85", "AHx", "RL", "DCT"];

fuzz_target!(|data: &[u8]| {
    let data = support::bounded(data);
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    match mode % 7 {
        0 => {
            let _ = decode_png_with_limits(rest, Some(MAX_PIXELS), Some(MAX_RAW_BYTES));
        }
        1 => {
            let _ = decode_jpeg_with_limit(rest, Some(MAX_PIXELS));
            let _ = decode_jpeg_luma_with_limit(rest, Some(MAX_PIXELS));
            let _ = decode_jpeg_raw_with_limit(rest, Some(MAX_PIXELS));
        }
        2 => {
            let _ = stream_probe::decode_jpx_bytes(rest, MAX_PIXELS);
        }
        3 => {
            if rest.len() < 4 {
                return;
            }
            let width = u32::from(u16::from_le_bytes([rest[0], rest[1]])).max(1);
            let height = u32::from(u16::from_le_bytes([rest[2], rest[3]])).max(1);
            let body = &rest[4..];
            let split = if mode & 0x10 != 0 && body.len() > 2 {
                let n = usize::from(body[0]).min(body.len() - 1);
                Some((&body[1..1 + n], &body[1 + n..]))
            } else {
                None
            };
            match split {
                Some((globals, image)) => {
                    let _ = stream_probe::decode_jbig2_bytes(
                        image,
                        Some(globals),
                        width,
                        height,
                        MAX_PIXELS,
                    );
                }
                None => {
                    let _ = stream_probe::decode_jbig2_bytes(body, None, width, height, MAX_PIXELS);
                }
            }
        }
        4 => {
            if rest.len() < 6 {
                return;
            }
            let columns = u32::from(u16::from_le_bytes([rest[0], rest[1]])).max(1);
            let rows = u32::from(u16::from_le_bytes([rest[2], rest[3]])).max(1);
            let k = i32::from(rest[4] as i8);
            let flags = rest[5];
            let _ = stream_probe::decode_ccitt_bytes(
                &rest[6..],
                columns,
                rows,
                k,
                flags & 1 != 0,
                flags & 2 != 0,
                flags & 4 != 0,
                flags & 8 != 0,
                MAX_PIXELS,
            );
        }
        5 => {
            let filter_name = match (mode >> 3) % 5 {
                0 => "FlateDecode",
                1 => "LZWDecode",
                2 => "ASCII85Decode",
                3 => "ASCIIHexDecode",
                _ => "RunLengthDecode",
            };
            let _ = stream_probe::decode_filtered_stream(
                &[filter_name],
                None,
                Some(1),
                rest,
                Some(MAX_RAW_BYTES),
            );
        }
        _ => {
            if rest.len() < 3 {
                return;
            }
            let width = u32::from(rest[0]).max(1);
            let height = u32::from(rest[1]).max(1);
            let filter = INLINE_FILTERS[usize::from(rest[2]) % INLINE_FILTERS.len()];
            let mut content = format!(
                "q 100 0 0 100 0 0 cm BI /W {width} /H {height} /CS /G /BPC 8 /F /{filter} ID "
            )
            .into_bytes();
            content.extend_from_slice(&rest[3..]);
            content.extend_from_slice(b" EI Q");
            let pdf = support::pdf_with_content(&content);
            let budget = ResourceBudget {
                max_raster_pixels: Some(MAX_PIXELS),
                max_memory_bytes: Some(MAX_RAW_BYTES),
                ..ResourceBudget::default()
            };
            if let Ok(source) = DocumentSource::from_bytes(pdf)
                && let Ok(doc) = PdfDocument::open_with_budget(&source, &budget)
            {
                let _ = doc.page(1);
                let _ = doc.rasterize(1, 72, None);
            }
        }
    }
});
