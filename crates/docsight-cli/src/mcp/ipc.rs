use super::security::{self, Limits};
use docsight_agent::AgentErrorRecord;
use docsight_core::DocsightError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, Read, Write};

pub(super) const FRAME_HEADER_BYTES: usize = 5;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FrameKind {
    RequestJson = 1,
    JsonHeader = 2,
    ArtifactBytes = 3,
    ErrorFrame = 4,
    EndStream = 5,
}

impl FrameKind {
    fn from_byte(byte: u8) -> Result<Self, DocsightError> {
        match byte {
            1 => Ok(Self::RequestJson),
            2 => Ok(Self::JsonHeader),
            3 => Ok(Self::ArtifactBytes),
            4 => Ok(Self::ErrorFrame),
            5 => Ok(Self::EndStream),
            other => Err(security::usage(format!("unknown IPC frame kind: {other}"))),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FrameLimits {
    pub max_request_bytes: usize,
    pub max_response_bytes: usize,
    pub max_artifact_bytes: u64,
}

impl From<&Limits> for FrameLimits {
    fn from(limits: &Limits) -> Self {
        Self {
            max_request_bytes: limits.max_request_bytes,
            max_response_bytes: limits.max_response_bytes,
            max_artifact_bytes: limits.max_artifact_bytes,
        }
    }
}

impl FrameLimits {
    pub(super) fn max_payload_bytes(self, kind: FrameKind) -> Result<u64, DocsightError> {
        match kind {
            FrameKind::RequestJson => Ok(self.max_request_bytes as u64),
            FrameKind::JsonHeader | FrameKind::ErrorFrame => Ok(self.max_response_bytes as u64),
            FrameKind::ArtifactBytes => Ok(self.max_artifact_bytes),
            FrameKind::EndStream => Ok(0),
        }
    }

    fn validate_payload_len(self, kind: FrameKind, len: u64) -> Result<(), DocsightError> {
        if kind == FrameKind::EndStream && len != 0 {
            return Err(security::usage("IPC end frame must have empty payload"));
        }
        let max_bytes = self.max_payload_bytes(kind)?;
        if len > max_bytes {
            let resource = match kind {
                FrameKind::RequestJson => "MCP request bytes",
                FrameKind::JsonHeader | FrameKind::ErrorFrame => "MCP response bytes",
                FrameKind::ArtifactBytes => "MCP artifact bytes",
                FrameKind::EndStream => "MCP end frame bytes",
            };
            return Err(security::limit(resource, max_bytes));
        }
        if !matches!(kind, FrameKind::ArtifactBytes | FrameKind::EndStream) && len == 0 {
            return Err(security::usage("empty IPC control frame payload"));
        }
        (FRAME_HEADER_BYTES as u64)
            .checked_add(len)
            .ok_or_else(|| security::usage("IPC frame length overflow"))?;
        Ok(())
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Frame {
    pub kind: FrameKind,
    pub payload: Vec<u8>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerRequest {
    pub schema: String,
    pub name: String,
    pub arguments: Value,
    pub limits: Limits,
    pub has_credentials: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerStats {
    pub worker_pid: u32,
    pub request_count: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cache_entries: usize,
    pub cache_bytes: usize,
    pub needs_recycle: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerResponseHeader {
    pub value_json: String,
    pub diagnostics_json: Vec<String>,
    pub artifact_len: Option<u64>,
    pub stats: WorkerStats,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerErrorPayload {
    pub error: AgentErrorRecord,
    pub stats: WorkerStats,
}

pub(super) enum WorkerReply {
    Output {
        header: WorkerResponseHeader,
        artifact: Option<Vec<u8>>,
        wire_bytes: u64,
    },
    Error {
        record: AgentErrorRecord,
        stats: WorkerStats,
        wire_bytes: u64,
    },
}

pub(super) fn write_frame(
    writer: &mut impl Write,
    kind: FrameKind,
    payload: &[u8],
    limits: FrameLimits,
) -> Result<u64, DocsightError> {
    let len_u32 = u32::try_from(payload.len())
        .map_err(|_| security::usage("IPC frame payload exceeds 32-bit length prefix"))?;
    let len_u64 = u64::from(len_u32);
    limits.validate_payload_len(kind, len_u64)?;
    let total = (FRAME_HEADER_BYTES as u64)
        .checked_add(len_u64)
        .ok_or_else(|| security::usage("IPC frame length overflow"))?;
    let mut header = [0_u8; FRAME_HEADER_BYTES];
    header[0] = kind as u8;
    header[1..].copy_from_slice(&len_u32.to_le_bytes());
    writer.write_all(&header).map_err(super::io_error)?;
    if !payload.is_empty() {
        writer.write_all(payload).map_err(super::io_error)?;
    }
    Ok(total)
}

pub(super) fn read_frame(
    reader: &mut impl Read,
    limits: FrameLimits,
) -> Result<Option<Frame>, DocsightError> {
    let mut header = [0_u8; FRAME_HEADER_BYTES];
    let mut read_bytes = 0_usize;
    while read_bytes < FRAME_HEADER_BYTES {
        match reader.read(&mut header[read_bytes..]) {
            Ok(0) => {
                if read_bytes == 0 {
                    return Ok(None);
                }
                return Err(security::usage("truncated IPC frame header"));
            }
            Ok(count) => {
                read_bytes += count;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(super::io_error(error)),
        }
    }
    let kind = FrameKind::from_byte(header[0])?;
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    let len_u64 = u64::from(len);
    limits.validate_payload_len(kind, len_u64)?;
    if len_u64 == 0 {
        return Ok(Some(Frame {
            kind,
            payload: Vec::new(),
        }));
    }
    let mut payload = Vec::new();
    let mut limited = reader.take(len_u64);
    limited.read_to_end(&mut payload).map_err(super::io_error)?;
    if payload.len() as u64 != len_u64 {
        return Err(security::usage("truncated IPC frame payload"));
    }
    Ok(Some(Frame { kind, payload }))
}

pub(super) fn read_request(
    reader: &mut impl Read,
    limits: FrameLimits,
) -> Result<Option<WorkerRequest>, DocsightError> {
    let Some(frame) = read_frame(reader, limits)? else {
        return Ok(None);
    };
    if frame.kind != FrameKind::RequestJson {
        return Err(security::usage("expected IPC request frame"));
    }
    let request: WorkerRequest = serde_json::from_slice(&frame.payload)
        .map_err(|_| security::usage("invalid isolated MCP request"))?;
    Ok(Some(request))
}

pub(super) fn write_reply_output(
    writer: &mut impl Write,
    header: &WorkerResponseHeader,
    artifact: Option<&[u8]>,
    limits: FrameLimits,
) -> Result<u64, DocsightError> {
    let mut header_bytes = security::BoundedBytes::new(limits.max_response_bytes);
    serde_json::to_writer(&mut header_bytes, header)
        .map_err(|_| security::limit("MCP response bytes", limits.max_response_bytes as u64))?;
    let mut wire = write_frame(
        writer,
        FrameKind::JsonHeader,
        &header_bytes.finish(),
        limits,
    )?;
    if let Some(bytes) = artifact {
        wire = wire
            .checked_add(write_frame(
                writer,
                FrameKind::ArtifactBytes,
                bytes,
                limits,
            )?)
            .ok_or_else(|| security::usage("IPC frame length overflow"))?;
    }
    wire = wire
        .checked_add(write_frame(writer, FrameKind::EndStream, &[], limits)?)
        .ok_or_else(|| security::usage("IPC frame length overflow"))?;
    writer.flush().map_err(super::io_error)?;
    Ok(wire)
}

pub(super) fn write_reply_error(
    writer: &mut impl Write,
    record: &AgentErrorRecord,
    stats: WorkerStats,
    limits: FrameLimits,
) -> Result<u64, DocsightError> {
    let payload = WorkerErrorPayload {
        error: record.clone(),
        stats,
    };
    let mut bytes = security::BoundedBytes::new(limits.max_response_bytes);
    serde_json::to_writer(&mut bytes, &payload)
        .map_err(|_| security::limit("MCP response bytes", limits.max_response_bytes as u64))?;
    let mut wire = write_frame(writer, FrameKind::ErrorFrame, &bytes.finish(), limits)?;
    wire = wire
        .checked_add(write_frame(writer, FrameKind::EndStream, &[], limits)?)
        .ok_or_else(|| security::usage("IPC frame length overflow"))?;
    writer.flush().map_err(super::io_error)?;
    Ok(wire)
}

pub(super) fn read_reply(
    reader: &mut impl Read,
    limits: FrameLimits,
) -> Result<WorkerReply, DocsightError> {
    let first = read_frame(reader, limits)?
        .ok_or_else(|| security::usage("isolated MCP worker closed output before replying"))?;
    let first_wire = (FRAME_HEADER_BYTES as u64)
        .checked_add(first.payload.len() as u64)
        .ok_or_else(|| security::usage("IPC frame length overflow"))?;
    match first.kind {
        FrameKind::ErrorFrame => {
            let error_payload: WorkerErrorPayload = serde_json::from_slice(&first.payload)
                .map_err(|_| security::usage("invalid isolated MCP error frame"))?;
            let end = read_frame(reader, limits)?
                .ok_or_else(|| security::usage("missing IPC end frame after error"))?;
            if end.kind != FrameKind::EndStream {
                return Err(security::usage("expected IPC end frame after error"));
            }
            let wire_bytes = first_wire
                .checked_add(FRAME_HEADER_BYTES as u64)
                .ok_or_else(|| security::usage("IPC frame length overflow"))?;
            Ok(WorkerReply::Error {
                record: error_payload.error,
                stats: error_payload.stats,
                wire_bytes,
            })
        }
        FrameKind::JsonHeader => {
            let header: WorkerResponseHeader = serde_json::from_slice(&first.payload)
                .map_err(|_| security::usage("invalid isolated MCP response header"))?;
            let mut wire_bytes = first_wire;
            let second = read_frame(reader, limits)?
                .ok_or_else(|| security::usage("missing IPC end frame after response header"))?;
            let artifact = match second.kind {
                FrameKind::EndStream => {
                    wire_bytes = wire_bytes
                        .checked_add(FRAME_HEADER_BYTES as u64)
                        .ok_or_else(|| security::usage("IPC frame length overflow"))?;
                    None
                }
                FrameKind::ArtifactBytes => {
                    wire_bytes = wire_bytes
                        .checked_add(FRAME_HEADER_BYTES as u64)
                        .and_then(|total| total.checked_add(second.payload.len() as u64))
                        .ok_or_else(|| security::usage("IPC frame length overflow"))?;
                    let end = read_frame(reader, limits)?
                        .ok_or_else(|| security::usage("missing IPC end frame after artifact"))?;
                    if end.kind != FrameKind::EndStream {
                        return Err(security::usage("expected IPC end frame after artifact"));
                    }
                    wire_bytes = wire_bytes
                        .checked_add(FRAME_HEADER_BYTES as u64)
                        .ok_or_else(|| security::usage("IPC frame length overflow"))?;
                    Some(second.payload)
                }
                _ => {
                    return Err(security::usage(
                        "unexpected IPC frame after response header",
                    ));
                }
            };
            let actual_len = artifact.as_ref().map(|bytes| bytes.len() as u64);
            if header.artifact_len != actual_len {
                return Err(security::usage(
                    "isolated MCP artifact length does not match response header",
                ));
            }
            Ok(WorkerReply::Output {
                header,
                artifact,
                wire_bytes,
            })
        }
        _ => Err(security::usage("unexpected initial IPC response frame")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn test_limits() -> FrameLimits {
        FrameLimits {
            max_request_bytes: 1024,
            max_response_bytes: 2048,
            max_artifact_bytes: 4096,
        }
    }

    #[test]
    fn binary_artifact_round_trip_uses_raw_payload_length() -> Result<(), Box<dyn std::error::Error>>
    {
        let limits = test_limits();
        let artifact: Vec<u8> = (0_u8..=255).cycle().take(1024).collect();
        let header = WorkerResponseHeader {
            value_json: r#"{"ok":true}"#.to_owned(),
            diagnostics_json: Vec::new(),
            artifact_len: Some(artifact.len() as u64),
            stats: WorkerStats {
                worker_pid: 42,
                request_count: 3,
                cache_hits: 2,
                cache_misses: 1,
                cache_entries: 1,
                cache_bytes: 128,
                needs_recycle: false,
            },
        };
        let mut wire = Vec::new();
        let written = write_reply_output(&mut wire, &header, Some(&artifact), limits)?;
        assert_eq!(written, wire.len() as u64);
        assert!(
            wire.len() < artifact.len() + 512,
            "wire bytes {} inflated beyond raw 1x framing",
            wire.len()
        );
        let reply = read_reply(&mut Cursor::new(&wire), limits)?;
        match reply {
            WorkerReply::Output {
                header: decoded_header,
                artifact: decoded_artifact,
                wire_bytes,
            } => {
                assert_eq!(wire_bytes, written);
                assert_eq!(decoded_header.value_json, header.value_json);
                assert_eq!(decoded_header.stats.worker_pid, 42);
                assert_eq!(decoded_artifact.as_deref(), Some(artifact.as_slice()));
            }
            WorkerReply::Error { .. } => return Err("unexpected error reply".into()),
        }
        Ok(())
    }

    #[test]
    fn frame_codec_enforces_exact_boundaries_and_rejects_malformed_frames()
    -> Result<(), Box<dyn std::error::Error>> {
        let limits = FrameLimits {
            max_request_bytes: 16,
            max_response_bytes: 32,
            max_artifact_bytes: 64,
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, FrameKind::ArtifactBytes, &[0xAB; 64], limits)?;
        let frame = read_frame(&mut Cursor::new(&buf), limits)?.ok_or("missing frame")?;
        assert_eq!(frame.kind, FrameKind::ArtifactBytes);
        assert_eq!(frame.payload.len(), 64);

        let mut overflow = Vec::new();
        assert!(matches!(
            write_frame(&mut overflow, FrameKind::ArtifactBytes, &[0xAB; 65], limits),
            Err(DocsightError::ResourceLimit { .. })
        ));
        let mut bad_header = [0_u8; FRAME_HEADER_BYTES];
        bad_header[0] = FrameKind::ArtifactBytes as u8;
        bad_header[1..].copy_from_slice(&65_u32.to_le_bytes());
        assert!(matches!(
            read_frame(&mut Cursor::new(bad_header), limits),
            Err(DocsightError::ResourceLimit { .. })
        ));

        let mut req_overflow = [0_u8; FRAME_HEADER_BYTES];
        req_overflow[0] = FrameKind::RequestJson as u8;
        req_overflow[1..].copy_from_slice(&17_u32.to_le_bytes());
        assert!(matches!(
            read_frame(&mut Cursor::new(req_overflow), limits),
            Err(DocsightError::ResourceLimit { .. })
        ));

        let mut resp_overflow = [0_u8; FRAME_HEADER_BYTES];
        resp_overflow[0] = FrameKind::JsonHeader as u8;
        resp_overflow[1..].copy_from_slice(&33_u32.to_le_bytes());
        assert!(matches!(
            read_frame(&mut Cursor::new(resp_overflow), limits),
            Err(DocsightError::ResourceLimit { .. })
        ));

        let mut unknown = [0_u8; FRAME_HEADER_BYTES];
        unknown[0] = 99;
        assert!(matches!(
            read_frame(&mut Cursor::new(unknown), limits),
            Err(DocsightError::InvalidArgument { .. })
        ));

        let mut non_empty_end = [0_u8; FRAME_HEADER_BYTES];
        non_empty_end[0] = FrameKind::EndStream as u8;
        non_empty_end[1..].copy_from_slice(&1_u32.to_le_bytes());
        assert!(matches!(
            read_frame(&mut Cursor::new(non_empty_end), limits),
            Err(DocsightError::InvalidArgument { .. })
        ));

        assert!(matches!(
            read_frame(&mut Cursor::new([2_u8, 4_u8, 0_u8]), limits),
            Err(DocsightError::InvalidArgument { .. })
        ));

        let mut truncated_payload = Vec::new();
        truncated_payload.push(FrameKind::ArtifactBytes as u8);
        truncated_payload.extend_from_slice(&64_u32.to_le_bytes());
        truncated_payload.extend_from_slice(&[1_u8; 8]);
        assert!(matches!(
            read_frame(&mut Cursor::new(truncated_payload), limits),
            Err(DocsightError::InvalidArgument { .. })
        ));

        assert!(read_frame(&mut Cursor::new(Vec::<u8>::new()), limits)?.is_none());
        Ok(())
    }

    #[test]
    fn reply_rejects_mismatched_artifact_length_and_missing_end_stream()
    -> Result<(), Box<dyn std::error::Error>> {
        let limits = test_limits();
        let header = WorkerResponseHeader {
            value_json: "{}".to_owned(),
            diagnostics_json: Vec::new(),
            artifact_len: Some(10),
            stats: WorkerStats::default(),
        };
        let header_bytes = serde_json::to_vec(&header)?;
        let mut buf = Vec::new();
        write_frame(&mut buf, FrameKind::JsonHeader, &header_bytes, limits)?;
        write_frame(&mut buf, FrameKind::ArtifactBytes, &[0_u8; 4], limits)?;
        write_frame(&mut buf, FrameKind::EndStream, &[], limits)?;
        assert!(read_reply(&mut Cursor::new(&buf), limits).is_err());

        let mut missing_end = Vec::new();
        write_frame(
            &mut missing_end,
            FrameKind::JsonHeader,
            &header_bytes,
            limits,
        )?;
        assert!(read_reply(&mut Cursor::new(&missing_end), limits).is_err());

        let mut leading_artifact = Vec::new();
        write_frame(
            &mut leading_artifact,
            FrameKind::ArtifactBytes,
            &[1, 2],
            limits,
        )?;
        write_frame(&mut leading_artifact, FrameKind::EndStream, &[], limits)?;
        assert!(read_reply(&mut Cursor::new(&leading_artifact), limits).is_err());
        Ok(())
    }
}
