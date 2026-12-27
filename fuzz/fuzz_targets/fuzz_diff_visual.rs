#![no_main]

use docsight_diff::compare_visual_rgb_buffers;
use libfuzzer_sys::fuzz_target;

mod support;

const MAX_SIDE: u32 = 128;

fn read_f32(bytes: &[u8]) -> f32 {
    if let Ok(raw) = <[u8; 4]>::try_from(bytes) {
        f32::from_le_bytes(raw)
    } else {
        1.0
    }
}

fn fill_rgb(seed: &[u8], width: u32, height: u32, mismatch: bool) -> Vec<u8> {
    let exact = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(3);
    if mismatch {
        let len = exact.saturating_sub(1);
        return seed.iter().copied().cycle().take(len).collect();
    }
    let mut out = vec![0_u8; exact];
    if !seed.is_empty() {
        for (dst, src) in out.iter_mut().zip(seed.iter().copied().cycle()) {
            *dst = src;
        }
    }
    out
}

fuzz_target!(|data: &[u8]| {
    let data = support::bounded(data);
    if data.len() < 11 {
        return;
    }
    let flags = data[0];
    let threshold = data[1];
    let bw = u32::from(data[2]) % (MAX_SIDE + 1);
    let bh = u32::from(data[3]) % (MAX_SIDE + 1);
    let aw = u32::from(data[4]) % (MAX_SIDE + 1);
    let ah = u32::from(data[5]) % (MAX_SIDE + 1);
    let scale = read_f32(&data[6..10]);
    let emit_png = flags & 1 != 0;
    let heatmap = flags & 2 != 0;
    let mismatch_before = flags & 4 != 0;
    let mismatch_after = flags & 8 != 0;
    let payload = &data[10..];
    let mid = payload.len() / 2;
    let before = fill_rgb(&payload[..mid], bw, bh, mismatch_before);
    let after = fill_rgb(&payload[mid..], aw, ah, mismatch_after);
    let first = compare_visual_rgb_buffers(
        &before, bw, bh, &after, aw, ah, threshold, scale, emit_png, heatmap,
    );
    let second = compare_visual_rgb_buffers(
        &before, bw, bh, &after, aw, ah, threshold, scale, emit_png, heatmap,
    );
    match (first, second) {
        (Ok(a), Ok(b)) => assert_eq!(a, b),
        (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
        results => panic!("non-deterministic visual diff: {results:?}"),
    }
});
