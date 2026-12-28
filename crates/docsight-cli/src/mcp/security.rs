use docsight_core::{DocsightError, ResourceBudget};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

pub const JOB_ENV: &str = "DOCSIGHT_MCP_REQUEST";
pub const WORKER_ENV: &str = "DOCSIGHT_MCP_WORKER";
pub const CONTRACT: &str = "docsight.mcp/v2";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub max_request_bytes: Option<usize>,
    pub max_response_bytes: Option<usize>,
    pub max_document_bytes: Option<u64>,
    pub max_artifact_bytes: Option<u64>,
    pub max_memory_bytes: Option<u64>,
    pub cpu_timeout_secs: Option<u64>,
    pub wall_timeout_secs: Option<u64>,
    pub max_output_bytes: Option<u64>,
    pub max_font_bytes: Option<u64>,
    pub max_pages: Option<u32>,
    pub max_raster_pixels: Option<u64>,
    pub max_contact_sheet_pages: Option<usize>,
}

impl Limits {
    pub fn validate(&self) -> Result<(), DocsightError> {
        let l = self;
        if let Some(req) = l.max_request_bytes
            && (req < 1024 || u32::try_from(req).is_err())
        {
            return Err(usage(
                "MCP policy resource limits are outside the supported ranges",
            ));
        }
        if let Some(resp) = l.max_response_bytes
            && (resp < 32_768 || u32::try_from(resp).is_err())
        {
            return Err(usage(
                "MCP policy resource limits are outside the supported ranges",
            ));
        }
        if let Some(artifact) = l.max_artifact_bytes
            && (artifact == 0 || artifact.checked_add(1).is_none())
        {
            return Err(usage(
                "MCP policy resource limits are outside the supported ranges",
            ));
        }
        let _ = l.job_output_bytes()?;
        l.to_resource_budget()?.validate()?;
        Ok(())
    }

    pub fn job_output_bytes(&self) -> Result<Option<u64>, DocsightError> {
        if let Some(explicit) = self.max_output_bytes {
            if explicit == 0 || explicit.checked_add(1).is_none() {
                return Err(usage(
                    "MCP max_output_bytes must be positive and non-overflowing",
                ));
            }
            return Ok(Some(explicit));
        }
        match (self.max_artifact_bytes, self.max_response_bytes) {
            (Some(artifact), Some(response)) => artifact
                .checked_add(response as u64)
                .and_then(|bytes| bytes.checked_add(4096))
                .map(Some)
                .ok_or_else(|| usage("MCP worker output limit overflows")),
            _ => Ok(None),
        }
    }

    pub fn to_resource_budget(&self) -> Result<ResourceBudget, DocsightError> {
        let output_bytes = self.job_output_bytes()?;
        let budget = ResourceBudget {
            max_memory_bytes: self.max_memory_bytes,
            max_cpu_secs: self.cpu_timeout_secs,
            max_wall_secs: self.wall_timeout_secs,
            max_output_bytes: output_bytes,
            max_document_bytes: self.max_document_bytes,
            max_font_bytes: self.max_font_bytes,
            max_pages: self.max_pages,
            max_raster_pixels: self.max_raster_pixels,
            max_contact_sheet_pages: self.max_contact_sheet_pages,
            ..ResourceBudget::default()
        };
        budget.validate()?;
        Ok(budget)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub schema: String,
    pub read_roots: Vec<PathBuf>,
    pub write_root: Option<PathBuf>,
    #[serde(deserialize_with = "tool_set")]
    pub allowed_tools: BTreeSet<String>,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub fresh_worker_per_call: bool,
    #[serde(default)]
    pub max_worker_requests: Option<u64>,
    #[serde(default)]
    pub allow_inline_images: bool,
    #[serde(default)]
    pub max_inline_image_bytes: Option<u64>,
}

fn tool_set<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeSet<String>, D::Error> {
    let values = Vec::<String>::deserialize(deserializer)?;
    let set: BTreeSet<String> = values.iter().cloned().collect();
    if set.len() != values.len() {
        return Err(serde::de::Error::custom("duplicate MCP tool permission"));
    }
    Ok(set)
}

pub fn usage(message: impl Into<String>) -> DocsightError {
    DocsightError::InvalidArgument {
        message: message.into(),
    }
}

pub fn denied(field: &str) -> DocsightError {
    DocsightError::AccessDenied {
        operation: format!("MCP {field}"),
    }
}

pub fn limit(resource: &str, maximum: u64) -> DocsightError {
    DocsightError::ResourceLimit {
        resource: resource.to_owned(),
        limit: maximum,
    }
}

pub fn path_string(path: &Path) -> Result<String, DocsightError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| usage("MCP paths must be valid UTF-8"))
}

pub fn bounded_file(path: &Path, maximum: u64) -> Result<Vec<u8>, DocsightError> {
    if !std::fs::symlink_metadata(path)
        .map_err(|source| DocsightError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .is_file()
    {
        return Err(usage(
            "MCP configuration and handoff files must be regular files",
        ));
    }
    let file = std::fs::File::open(path).map_err(|source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take(
        maximum
            .checked_add(1)
            .ok_or_else(|| usage("MCP file limit overflows"))?,
    )
    .read_to_end(&mut bytes)
    .map_err(|source| DocsightError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if bytes.len() as u64 > maximum {
        return Err(limit("MCP file bytes", maximum));
    }
    Ok(bytes)
}

impl Policy {
    pub fn validate_credentials(&self, credential_paths: &[&Path]) -> Result<(), DocsightError> {
        for path in credential_paths {
            let path = path
                .canonicalize()
                .map_err(|_| usage("MCP host credential file is unavailable"))?;
            if !path.is_file()
                || self.read_roots.iter().any(|root| path.starts_with(root))
                || self
                    .write_root
                    .as_ref()
                    .is_some_and(|root| path.starts_with(root))
            {
                return Err(usage(
                    "MCP credential files must be regular files outside input and output roots",
                ));
            }
        }
        Ok(())
    }

    pub fn parse_json(bytes: &[u8], catalog: &[Value]) -> Result<Self, DocsightError> {
        if bytes.len() as u64 > 65_536 {
            return Err(limit("MCP file bytes", 65_536));
        }
        let policy: Self = serde_json::from_slice(bytes)
            .map_err(|_| usage("invalid MCP policy; expected docsight.mcp-policy/v1"))?;
        if policy.schema != "docsight.mcp-policy/v1"
            || policy.read_roots.is_empty()
            || policy.allowed_tools.is_empty()
        {
            return Err(usage(
                "MCP policy requires its version, non-empty read_roots and allowed_tools",
            ));
        }
        for name in &policy.allowed_tools {
            if !catalog
                .iter()
                .any(|tool| tool["name"].as_str() == Some(name))
            {
                return Err(usage("MCP policy names an unknown tool"));
            }
            if writes_artifact(name)
                && policy.write_root.is_none()
                && !(name == "render_crop" && policy.allow_inline_images)
            {
                return Err(usage("MCP artifact tools require write_root"));
            }
        }
        policy.limits.validate()?;
        if policy.max_worker_requests == Some(0) {
            return Err(usage("MCP max_worker_requests must be at least 1"));
        }
        if policy.max_inline_image_bytes == Some(0) {
            return Err(usage("MCP max_inline_image_bytes must be at least 1"));
        }
        Ok(policy)
    }

    pub fn load(path: &Path, catalog: &[Value]) -> Result<Self, DocsightError> {
        let bytes = bounded_file(path, 65_536)?;
        let mut policy = Self::parse_json(&bytes, catalog)?;
        let base = path
            .parent()
            .ok_or_else(|| usage("MCP policy has no parent"))?;
        for root in &mut policy.read_roots {
            *root = canonical_directory(&base.join(&*root))?;
        }
        policy.read_roots.sort();
        policy.read_roots.dedup();
        policy.write_root = policy
            .write_root
            .map(|root| canonical_directory(&base.join(root)))
            .transpose()?;
        if let Some(output) = &policy.write_root {
            for input in &policy.read_roots {
                if output.starts_with(input) || input.starts_with(output) {
                    return Err(usage("MCP read and write roots must be disjoint"));
                }
            }
        }
        Ok(policy)
    }

    pub fn authorize(
        &self,
        name: &str,
        arguments: &Value,
        catalog: &[Value],
    ) -> Result<Value, DocsightError> {
        if !catalog
            .iter()
            .any(|tool| tool["name"].as_str() == Some(name))
        {
            return Err(usage("unknown MCP tool"));
        }
        if !self.allowed_tools.contains(name) {
            return Err(denied("tool"));
        }
        validate_arguments(name, arguments, catalog)?;
        let mut authorized = arguments.clone();
        for key in ["path", "before", "after", "bundle_path"] {
            if let Some(raw) = arguments.get(key).and_then(Value::as_str) {
                let path = Path::new(raw);
                if !path.is_absolute() {
                    return Err(denied("relative input path"));
                }
                let metadata = std::fs::symlink_metadata(path).map_err(|_| denied("input path"))?;
                if !metadata.is_file() || metadata.file_type().is_symlink() {
                    return Err(denied("input file type"));
                }
                let canonical = path.canonicalize().map_err(|_| denied("input path"))?;
                let input_allowed = self
                    .read_roots
                    .iter()
                    .any(|root| canonical.starts_with(root));
                let bundle_allowed = name == "replay_bundle"
                    && self
                        .write_root
                        .as_ref()
                        .is_some_and(|root| canonical.parent() == Some(root));
                if !(input_allowed || bundle_allowed) {
                    return Err(denied("input path"));
                }
                authorized[key] = Value::String(path_string(&canonical)?);
            }
        }
        if name == "render_crop" {
            let has_out = arguments.get("out").is_some();
            let inline_image = arguments
                .get("inline_image")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_out && !inline_image {
                return Err(usage("render_crop requires 'out' or 'inline_image': true"));
            }
            if inline_image && !self.allow_inline_images {
                return Err(denied("inline images"));
            }
        }
        if let Some(raw) = arguments.get("out").and_then(Value::as_str) {
            authorized["out"] = Value::String(path_string(&self.output_path(raw)?)?);
        }
        Ok(authorized)
    }

    pub fn output_path(&self, raw: &str) -> Result<PathBuf, DocsightError> {
        let root = self
            .write_root
            .as_ref()
            .ok_or_else(|| denied("artifact writes"))?;
        let path = Path::new(raw);
        if path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(denied("output traversal"));
        }
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        };
        let parent = path.parent().ok_or_else(|| denied("output parent"))?;
        if parent.canonicalize().map_err(|_| denied("output parent"))? != *root {
            return Err(denied("output path"));
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| denied("output filename"))?;
        let stem = name
            .split('.')
            .next()
            .ok_or_else(|| denied("output filename"))?
            .to_ascii_uppercase();
        if name.len() > 255
            || !name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
            || name.ends_with('.')
            || matches!(
                stem.as_str(),
                "CON"
                    | "PRN"
                    | "AUX"
                    | "NUL"
                    | "COM1"
                    | "COM2"
                    | "COM3"
                    | "COM4"
                    | "COM5"
                    | "COM6"
                    | "COM7"
                    | "COM8"
                    | "COM9"
                    | "LPT1"
                    | "LPT2"
                    | "LPT3"
                    | "LPT4"
                    | "LPT5"
                    | "LPT6"
                    | "LPT7"
                    | "LPT8"
                    | "LPT9"
            )
        {
            return Err(denied("non-portable output filename"));
        }
        let path = root.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => return Err(denied("existing output")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(denied("output metadata")),
        }
        Ok(path)
    }
}

fn canonical_directory(path: &Path) -> Result<PathBuf, DocsightError> {
    let path = path
        .canonicalize()
        .map_err(|_| usage("MCP policy directory is unavailable"))?;
    if !path.is_dir() || path.parent().is_none() {
        return Err(usage(
            "MCP policy roots must be existing non-root directories",
        ));
    }
    Ok(path)
}

pub fn writes_artifact(name: &str) -> bool {
    matches!(
        name,
        "render_crop" | "render_contact_sheet" | "create_bundle"
    )
}

pub fn validate_arguments(
    name: &str,
    arguments: &Value,
    catalog: &[Value],
) -> Result<(), DocsightError> {
    let tool = catalog
        .iter()
        .find(|tool| tool["name"].as_str() == Some(name))
        .ok_or_else(|| usage("unknown MCP tool"))?;
    let args = arguments
        .as_object()
        .ok_or_else(|| usage("MCP tool arguments must be an object"))?;
    let schema = &tool["inputSchema"];
    let properties = schema["properties"]
        .as_object()
        .ok_or_else(|| usage("invalid MCP tool contract"))?;
    for key in schema["required"]
        .as_array()
        .ok_or_else(|| usage("invalid MCP required contract"))?
    {
        let key = key
            .as_str()
            .ok_or_else(|| usage("invalid MCP required field"))?;
        if !args.contains_key(key) {
            return Err(usage(format!("missing required MCP argument: {key}")));
        }
    }
    for (key, value) in args {
        let property = properties.get(key).ok_or_else(|| {
            usage("unknown MCP argument; credentials belong in host configuration")
        })?;
        let valid = match property["type"].as_str() {
            Some("string") => value
                .as_str()
                .is_some_and(|text| !text.is_empty() && !text.contains('\0')),
            Some("integer") => value.as_u64().is_some_and(|number| {
                property["minimum"]
                    .as_u64()
                    .is_some_and(|min| number >= min)
                    && property
                        .get("maximum")
                        .and_then(Value::as_u64)
                        .is_none_or(|max| number <= max)
            }),
            Some("boolean") => value.is_boolean(),
            Some("array") => value.as_array().is_some_and(|items| {
                !items.is_empty()
                    && items
                        .iter()
                        .all(|item| item.as_str().is_some_and(|text| !text.is_empty()))
            }),
            _ => false,
        };
        if !valid {
            return Err(usage(format!("invalid MCP argument type or bound: {key}")));
        }
        if let Some(items) = value.as_array() {
            let distinct: BTreeSet<String> = items.iter().map(Value::to_string).collect();
            if distinct.len() != items.len() {
                return Err(usage(format!("duplicate MCP argument items: {key}")));
            }
            if let Some(allowed) = property["items"]["enum"].as_array()
                && items.iter().any(|item| !allowed.contains(item))
            {
                return Err(usage(format!("invalid MCP argument items: {key}")));
            }
        }
        if let Some(allowed) = property.get("enum").and_then(Value::as_array)
            && !allowed.contains(value)
        {
            return Err(usage(format!("invalid MCP argument choice: {key}")));
        }
    }
    Ok(())
}

pub struct BoundedBytes {
    bytes: Vec<u8>,
    limit: Option<usize>,
    exceeded: bool,
}

impl BoundedBytes {
    pub fn new(limit: Option<usize>) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            exceeded: false,
        }
    }
    pub fn exceeded(&self) -> bool {
        self.exceeded
    }
    pub fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

impl Write for BoundedBytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Some(limit) = self.limit
            && self
                .bytes
                .len()
                .checked_add(bytes.len())
                .is_none_or(|size| size > limit)
        {
            self.exceeded = true;
            return Err(std::io::Error::other("MCP response limit exceeded"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Limits, Policy};
    use docsight_core::DocsightError;
    use serde_json::{Value, json};
    use std::io::Write;

    #[test]
    fn published_policy_limits_match_runtime_defaults_and_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let schema: Value =
            serde_json::from_str(include_str!("../../../../schemas/v2/mcp-policy.json"))?;
        let values = serde_json::to_value(Limits::default())?;
        for (key, value) in values.as_object().ok_or("limits object")? {
            let contract = &schema["properties"]["limits"]["properties"][key];
            assert_eq!(contract["default"], *value, "{key}");
            let mut min_candidate = values.clone();
            min_candidate[key] = contract["minimum"].clone();
            serde_json::from_value::<Limits>(min_candidate)?.validate()?;
            let minimum = contract["minimum"].as_u64().ok_or("minimum")?;
            let mut below_candidate = values.clone();
            below_candidate[key] = json!(minimum - 1);
            assert!(
                matches!(
                    serde_json::from_value::<Limits>(below_candidate)?.validate(),
                    Err(DocsightError::InvalidArgument { .. })
                ),
                "{key}={}",
                minimum - 1
            );
            if let Some(maximum) = contract.get("maximum").and_then(Value::as_u64) {
                let mut max_candidate = values.clone();
                max_candidate[key] = json!(maximum);
                serde_json::from_value::<Limits>(max_candidate)?.validate()?;
                let mut above_candidate = values.clone();
                above_candidate[key] = json!(maximum + 1);
                assert!(
                    matches!(
                        serde_json::from_value::<Limits>(above_candidate)?.validate(),
                        Err(DocsightError::InvalidArgument { .. })
                    ),
                    "{key}={}",
                    maximum + 1
                );
            }
        }
        let expanded: Limits = serde_json::from_value(json!({
            "max_memory_bytes": 2_u64 * 1024 * 1024 * 1024,
            "cpu_timeout_secs": 600,
            "wall_timeout_secs": 1800,
            "max_output_bytes": 256_u64 * 1024 * 1024,
            "max_font_bytes": 64_u64 * 1024 * 1024,
            "max_pages": 50_000,
            "max_raster_pixels": 100_000_000_u64,
            "max_contact_sheet_pages": 256
        }))?;
        expanded.validate()?;
        let budget = expanded.to_resource_budget()?;
        assert_eq!(budget.max_memory_bytes, Some(2 * 1024 * 1024 * 1024));
        assert_eq!(budget.max_cpu_secs, Some(600));
        assert_eq!(budget.max_wall_secs, Some(1800));
        assert_eq!(budget.max_output_bytes, Some(256 * 1024 * 1024));
        assert_eq!(budget.max_font_bytes, Some(64 * 1024 * 1024));
        assert_eq!(budget.max_pages, Some(50_000));
        assert_eq!(budget.max_raster_pixels, Some(100_000_000));
        assert_eq!(budget.max_contact_sheet_pages, Some(256));
        Ok(())
    }

    #[test]
    fn inline_image_policy_gates_authorization_and_supports_inline_only_mode()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let input = directory.path().join("input");
        std::fs::create_dir(&input)?;
        let doc = input.join("doc.pdf");
        std::fs::write(&doc, b"%PDF-1.4\n")?;
        let catalog = super::super::list_tools()?;

        let mut denied_file = tempfile::NamedTempFile::new_in(directory.path())?;
        serde_json::to_writer(
            denied_file.as_file_mut(),
            &json!({
                "schema": "docsight.mcp-policy/v1",
                "read_roots": [input],
                "allowed_tools": ["render_crop"]
            }),
        )?;
        denied_file.flush()?;
        assert!(Policy::load(denied_file.path(), &catalog).is_err());

        let mut zero_limit = tempfile::NamedTempFile::new_in(directory.path())?;
        serde_json::to_writer(
            zero_limit.as_file_mut(),
            &json!({
                "schema": "docsight.mcp-policy/v1",
                "read_roots": [input],
                "allowed_tools": ["render_crop"],
                "allow_inline_images": true,
                "max_inline_image_bytes": 0
            }),
        )?;
        zero_limit.flush()?;
        assert!(Policy::load(zero_limit.path(), &catalog).is_err());

        let mut inline_only = tempfile::NamedTempFile::new_in(directory.path())?;
        serde_json::to_writer(
            inline_only.as_file_mut(),
            &json!({
                "schema": "docsight.mcp-policy/v1",
                "read_roots": [input],
                "allowed_tools": ["render_crop"],
                "allow_inline_images": true,
                "max_inline_image_bytes": 4096
            }),
        )?;
        inline_only.flush()?;
        let policy = Policy::load(inline_only.path(), &catalog)?;
        assert!(policy.allow_inline_images);
        assert_eq!(policy.max_inline_image_bytes, Some(4096));
        assert!(
            policy
                .authorize(
                    "render_crop",
                    &json!({"path": doc, "page": 1, "inline_image": true}),
                    &catalog,
                )
                .is_ok()
        );
        assert!(matches!(
            policy.authorize("render_crop", &json!({"path": doc, "page": 1}), &catalog),
            Err(DocsightError::InvalidArgument { .. })
        ));
        assert!(matches!(
            policy.authorize(
                "render_crop",
                &json!({"path": doc, "page": 1, "out": "crop.png"}),
                &catalog,
            ),
            Err(DocsightError::AccessDenied { .. })
        ));

        let output = directory.path().join("output");
        std::fs::create_dir(&output)?;
        let mut disabled_file = tempfile::NamedTempFile::new_in(directory.path())?;
        serde_json::to_writer(
            disabled_file.as_file_mut(),
            &json!({
                "schema": "docsight.mcp-policy/v1",
                "read_roots": [input],
                "write_root": output,
                "allowed_tools": ["render_crop"]
            }),
        )?;
        disabled_file.flush()?;
        let disabled = Policy::load(disabled_file.path(), &catalog)?;
        assert!(!disabled.allow_inline_images);
        assert!(matches!(
            disabled.authorize(
                "render_crop",
                &json!({"path": doc, "page": 1, "inline_image": true}),
                &catalog,
            ),
            Err(DocsightError::AccessDenied { .. })
        ));

        let mut sheet_without_write = tempfile::NamedTempFile::new_in(directory.path())?;
        serde_json::to_writer(
            sheet_without_write.as_file_mut(),
            &json!({
                "schema": "docsight.mcp-policy/v1",
                "read_roots": [input],
                "allowed_tools": ["render_contact_sheet"],
                "allow_inline_images": true
            }),
        )?;
        sheet_without_write.flush()?;
        assert!(Policy::load(sheet_without_write.path(), &catalog).is_err());
        Ok(())
    }

    #[test]
    fn policy_rejects_unknown_duplicate_and_overlapping_permissions()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let input = directory.path().join("input");
        let output = directory.path().join("output");
        std::fs::create_dir(&input)?;
        std::fs::create_dir(&output)?;
        let base = json!({"schema":"docsight.mcp-policy/v1","read_roots":[input],"write_root":output,"allowed_tools":["inspect_document"]});
        let catalog = super::super::list_tools()?;
        for change in [
            json!({"schema":"docsight.mcp-policy/v0"}),
            json!({"allowed_tools":["inspect_document","inspect_document"]}),
            json!({"allowed_tools":["run_shell"]}),
            json!({"allowed_tools":[]}),
            json!({"read_roots":[]}),
            json!({"write_root":input}),
            json!({"unknown":"ignored"}),
        ] {
            let mut policy = base.clone();
            for (key, value) in change.as_object().ok_or("changes")? {
                policy[key] = value.clone();
            }
            let mut file = tempfile::NamedTempFile::new_in(directory.path())?;
            serde_json::to_writer(file.as_file_mut(), &policy)?;
            file.flush()?;
            assert!(Policy::load(file.path(), &catalog).is_err(), "{change}");
        }
        Ok(())
    }
}
