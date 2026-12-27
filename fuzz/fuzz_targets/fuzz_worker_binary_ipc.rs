#![no_main]

use docsight_cli::mcp_protocol::ipc::{
    FrameKind, FrameLimits, WorkerResponseHeader, WorkerStats, read_frame, read_reply_streaming,
    read_request, write_frame, write_reply_output_streaming,
};
use libfuzzer_sys::fuzz_target;
use serde_json::value::RawValue;
use std::io::Cursor;

mod support;

fuzz_target!(|data: &[u8]| {
    let data = support::bounded(data);
    if data.len() < 4 {
        return;
    }
    let mode = data[0];
    let limits = FrameLimits {
        max_request_bytes: Some(usize::from(data[1]).saturating_mul(64).max(16)),
        max_response_bytes: Some(usize::from(data[2]).saturating_mul(128).max(32)),
        max_artifact_bytes: Some(u64::from(data[3]).saturating_mul(1024).max(64)),
    };
    let payload = &data[4..];
    match mode % 4 {
        0 => {
            let mut cursor = Cursor::new(payload);
            let _ = read_frame(&mut cursor, limits);
            let mut req_cursor = Cursor::new(payload);
            let _ = read_request(&mut req_cursor, limits);
        }
        1 => {
            let mut cursor = Cursor::new(payload);
            let _ = read_reply_streaming(&mut cursor, limits, |_chunk| Ok(()));
        }
        2 => {
            let kind = match mode >> 2 {
                0 => FrameKind::RequestJson,
                1 => FrameKind::JsonHeader,
                2 => FrameKind::ArtifactChunk,
                3 => FrameKind::ErrorFrame,
                _ => FrameKind::EndStream,
            };
            let mut wire = Vec::new();
            if write_frame(&mut wire, kind, payload, limits).is_ok() {
                let mut cursor = Cursor::new(&wire);
                let decoded = read_frame(&mut cursor, limits);
                if let Ok(Some(frame)) = decoded {
                    assert_eq!(frame.kind, kind);
                    assert_eq!(frame.payload, payload);
                }
            }
        }
        _ => {
            let declared_len = if payload.len() >= 8 {
                let mut raw = [0_u8; 8];
                raw.copy_from_slice(&payload[..8]);
                Some(u64::from_le_bytes(raw))
            } else {
                Some(payload.len() as u64)
            };
            let artifact_body = payload.get(8..).unwrap_or(&[]);
            let digest = if mode & 4 != 0 {
                Some("0".repeat(64))
            } else {
                None
            };
            if let Ok(value_json) = RawValue::from_string("{}".to_owned()) {
                let header = WorkerResponseHeader {
                    value_json,
                    diagnostics_json: Vec::new(),
                    artifact_len: declared_len,
                    artifact_sha256: digest,
                    stats: WorkerStats::default(),
                };
                let mut wire = Vec::new();
                let mut artifact_cursor = Cursor::new(artifact_body);
                let _ = write_reply_output_streaming(
                    &mut wire,
                    &header,
                    Some(&mut artifact_cursor),
                    limits,
                );
                let mut reader = Cursor::new(&wire);
                let _ = read_reply_streaming(&mut reader, limits, |_chunk| Ok(()));
            }
        }
    }
});
