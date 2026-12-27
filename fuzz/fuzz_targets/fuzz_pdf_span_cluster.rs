#![no_main]

use docsight_core::Rect;
use docsight_tables::{RulingSegment, TextSpanItem, detect_tables};
use libfuzzer_sys::fuzz_target;

mod support;

fn read_f32(bytes: &[u8]) -> f32 {
    if let Ok(raw) = <[u8; 4]>::try_from(bytes) {
        f32::from_le_bytes(raw)
    } else {
        0.0
    }
}

fuzz_target!(|data: &[u8]| {
    let data = support::bounded(data);
    if data.len() < 8 {
        return;
    }
    let page_width = read_f32(&data[0..4]);
    let page_height = read_f32(&data[4..8]);
    let mut spans = Vec::new();
    let mut rulings = Vec::new();
    for (index, chunk) in data[8..].chunks(22).enumerate() {
        if chunk.len() < 18 {
            continue;
        }
        let kind = chunk[0];
        let x0 = read_f32(&chunk[1..5]);
        let y0 = read_f32(&chunk[5..9]);
        let x1 = read_f32(&chunk[9..13]);
        let y1 = read_f32(&chunk[13..17]);
        if kind & 1 == 0 {
            let font_size = if chunk.len() >= 22 {
                read_f32(&chunk[18..22])
            } else {
                f32::from(chunk[17].max(1))
            };
            if let Ok(bbox) = Rect::new(x0, y0, x1, y1) {
                spans.push(TextSpanItem {
                    text: format!("{index}:{}", chunk[17]),
                    bbox,
                    font_size,
                    bold: kind & 2 != 0,
                });
            }
        } else {
            rulings.push(RulingSegment { x0, y0, x1, y1 });
        }
    }
    let first = detect_tables(1, &spans, &rulings, page_width, page_height);
    let second = detect_tables(1, &spans, &rulings, page_width, page_height);
    match (first, second) {
        (Ok(first), Ok(second)) => assert_eq!(first, second),
        (Err(first), Err(second)) => assert_eq!(first.to_string(), second.to_string()),
        results => panic!("non-deterministic table detection: {results:?}"),
    }
});
