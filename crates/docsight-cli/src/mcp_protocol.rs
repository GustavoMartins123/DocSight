#[path = "mcp/ipc.rs"]
pub mod ipc;
#[path = "mcp/security.rs"]
pub mod security;

use docsight_core::DocsightError;
use serde::Deserialize;
use serde_json::Value;
use std::io::{self, BufRead};
use std::path::PathBuf;

fn deserialize_present_id<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default, deserialize_with = "deserialize_present_id")]
    pub id: Option<Value>,
    pub method: String,
    pub params: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    pub name: String,
    pub arguments: Value,
    pub _meta: Option<serde_json::Map<String, Value>>,
}

pub fn validate_request_id(jsonrpc: &str, id: &Value) -> bool {
    jsonrpc == "2.0"
        && (id.is_null()
            || id.as_str().is_some_and(|value| value.len() <= 128)
            || id.as_i64().is_some()
            || id.as_u64().is_some())
}

pub fn read_frame(
    reader: &mut impl BufRead,
    maximum: Option<usize>,
) -> Result<Option<Vec<u8>>, DocsightError> {
    let mut line = Vec::new();
    loop {
        let buffer = reader.fill_buf().map_err(io_error)?;
        if buffer.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let count = newline.unwrap_or(buffer.len());
        if let Some(limit) = maximum
            && line
                .len()
                .checked_add(count)
                .is_none_or(|size| size > limit)
        {
            return Err(security::limit("MCP request bytes", limit as u64));
        }
        line.extend_from_slice(&buffer[..count]);
        reader.consume(count + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(Some(line));
        }
    }
}

pub fn list_tools() -> Result<Vec<Value>, DocsightError> {
    serde_json::from_str(include_str!("mcp/tools.json")).map_err(serialization_error)
}

pub fn serialization_error(source: serde_json::Error) -> DocsightError {
    DocsightError::Io {
        path: PathBuf::from("<mcp-response>"),
        source: io::Error::other(source),
    }
}

pub fn io_error(source: io::Error) -> DocsightError {
    DocsightError::Io {
        path: PathBuf::from("<mcp-stdio>"),
        source,
    }
}
