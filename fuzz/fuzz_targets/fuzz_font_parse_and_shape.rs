#![no_main]

use docsight_core::{ByteSource, MemByteSource};
use docsight_fonts::{FontBook, FontFace};
use libfuzzer_sys::fuzz_target;
use std::sync::{Arc, OnceLock};

mod support;

fn bundled() -> Option<&'static Arc<FontBook>> {
    static BOOK: OnceLock<Option<Arc<FontBook>>> = OnceLock::new();
    BOOK.get_or_init(|| FontBook::bundled_shared().ok())
        .as_ref()
}

fn read_f32(bytes: &[u8]) -> f32 {
    if let Ok(raw) = <[u8; 4]>::try_from(bytes) {
        f32::from_le_bytes(raw)
    } else {
        12.0
    }
}

fuzz_target!(|data: &[u8]| {
    let data = support::bounded(data);
    if data.len() < 8 {
        return;
    }
    let flags = data[0];
    let text_len = usize::from(data[1]).min(data.len() - 8);
    let size = read_f32(&data[2..6]);
    let glyph_id = u16::from_le_bytes([data[6], data[7]]);
    let text_bytes = &data[8..8 + text_len];
    let font_bytes = &data[8 + text_len..];
    let text = String::from_utf8_lossy(text_bytes);
    let rtl = flags & 1 != 0;

    if flags & 2 == 0 {
        let shared: Arc<[u8]> = Arc::from(font_bytes);
        if let Ok(face) = FontFace::parse_bytes(shared) {
            if let Ok(session) = face.shaping_session() {
                let _ = session.shape_with_direction(&text, size, rtl);
            }
            let _ = face.glyph_coverage(&text);
            let _ = face.rasterize(glyph_id, size);
        }
    } else {
        let source: Arc<dyn ByteSource> = Arc::new(MemByteSource::new(font_bytes.to_vec()));
        let max_bytes = (flags & 4 != 0).then_some(512 * 1024_u64);
        if let Ok(face) = FontFace::parse_sfnt_source(source, max_bytes) {
            if let Ok(session) = face.shaping_session() {
                let _ = session.shape(&text, size);
            }
            let _ = face.glyph_coverage(&text);
        }
    }

    if let Some(book) = bundled()
        && let Ok(face) = book.resolve("Liberation Sans", flags & 8 != 0, flags & 16 != 0)
        && let Ok(session) = face.shaping_session()
    {
        let first = session.shape_with_direction(&text, size, rtl);
        let second = session.shape_with_direction(&text, size, rtl);
        match (first, second) {
            (Ok(a), Ok(b)) => assert_eq!(a, b),
            (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
            results => panic!("non-deterministic font shaping: {results:?}"),
        }
        let _ = face.glyph_coverage(&text);
        if size.is_finite() && size > 0.0 && size <= 128.0 {
            let _ = face.rasterize(glyph_id, size);
        }
    }
});
