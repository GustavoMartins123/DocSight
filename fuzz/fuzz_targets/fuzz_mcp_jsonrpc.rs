#![no_main]

use docsight_cli::mcp_protocol::{
    JsonRpcRequest, ToolCall, list_tools, read_frame, security, validate_request_id,
};
use libfuzzer_sys::fuzz_target;
use serde_json::Value;
use std::io::Cursor;
use std::sync::OnceLock;

mod support;

fn catalog() -> Option<&'static Vec<Value>> {
    static CATALOG: OnceLock<Option<Vec<Value>>> = OnceLock::new();
    CATALOG.get_or_init(|| list_tools().ok()).as_ref()
}

fuzz_target!(|data: &[u8]| {
    let Some(catalog) = catalog() else {
        return;
    };
    let data = support::bounded(data);
    if data.len() < 2 {
        return;
    }
    let mode = data[0];
    let max_bytes = Some((usize::from(data[1]) + 1) * 512);
    let payload = &data[2..];
    match mode % 4 {
        0 => {
            let mut cursor = Cursor::new(payload);
            while let Ok(Some(line)) = read_frame(&mut cursor, max_bytes) {
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                if let Ok(req) = serde_json::from_slice::<JsonRpcRequest>(&line) {
                    if let Some(id) = &req.id {
                        let _ = validate_request_id(&req.jsonrpc, id);
                    }
                    if req.method == "tools/call"
                        && let Some(params) = req.params
                        && let Ok(call) = serde_json::from_value::<ToolCall>(params)
                    {
                        let _ = security::validate_arguments(&call.name, &call.arguments, catalog);
                    }
                }
            }
        }
        1 => {
            let _ = security::Policy::parse_json(payload, catalog);
        }
        2 => {
            if let Ok(limits) = serde_json::from_slice::<security::Limits>(payload) {
                let _ = limits.validate();
                let _ = limits.to_resource_budget();
            }
        }
        _ => {
            if let Ok(value) = serde_json::from_slice::<Value>(payload)
                && !catalog.is_empty()
            {
                let tool = &catalog[usize::from(mode >> 2) % catalog.len()];
                if let Some(name) = tool["name"].as_str() {
                    let _ = security::validate_arguments(name, &value, catalog);
                }
            }
        }
    }
});
