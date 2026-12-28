use crate::mcp::session_cache::{SessionCache, SessionCacheKey};
use docsight_agent::{
    AgentErrorEnvelope, ProjectionProfile, QueryLimits, WarningMode, apply_bounded_collection,
    format_warnings_json,
};
use docsight_core::{
    Diagnostic, DiagnosticSeverity, DocsightError, Document, DocumentFormat, DocumentSource,
    ObjectId, ResourceBudget, compute_coverage, compute_evidence,
};
use docsight_diff::{DiffOptions, diff_documents_with_passwords_and_budget};
use docsight_render::{
    CONTACT_SHEET_DEFAULT_DPI, ContactSheetRequest, HitQuery, PreparedDocument, RenderRequest,
    RenderTarget, contact_sheet_prepared_to_writer, glyph_coverage_prepared,
    render_prepared_to_writer,
    trace::{
        ArtifactLimits, create_proof_bundle_prepared, read_proof_bundle_with_limits,
        read_trace_with_limits, reproduction_fingerprint,
        verify_proof_bundle_with_password_and_budget, verify_trace_with_password,
    },
};
use docsight_search::{
    FindMode, FindObjectKind, FindRequest, PageRange, SemanticKind, execute_spatial_query,
};
use docsight_tables::{
    write_table_csv, write_table_html, write_table_json, write_table_markdown, write_table_tsv,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

struct BatchContext {
    cache: Option<SessionCache>,
    password: Vec<u8>,
    before_password: Vec<u8>,
    after_password: Vec<u8>,
    max_document_bytes: Option<u64>,
    budget: ResourceBudget,
    default_warning_mode: WarningMode,
    written_outputs: BTreeSet<PathBuf>,
}

impl BatchContext {
    fn open_source(
        &mut self,
        path: &Path,
    ) -> Result<(Option<SessionCacheKey>, Arc<DocumentSource>), DocsightError> {
        if let Some(cache) = self.cache.as_mut() {
            let (key, source) = cache.open_source(path, self.max_document_bytes)?;
            Ok((Some(key), source))
        } else {
            Ok((
                None,
                Arc::new(DocumentSource::open_with_optional_limit(
                    path,
                    self.max_document_bytes,
                )?),
            ))
        }
    }

    fn open_source_semantic(
        &mut self,
        path: &Path,
    ) -> Result<(Option<SessionCacheKey>, Arc<DocumentSource>), DocsightError> {
        if let Some(cache) = self.cache.as_mut() {
            let (key, source) = cache.open_source_semantic(path, self.max_document_bytes)?;
            Ok((Some(key), source))
        } else {
            Ok((
                None,
                Arc::new(DocumentSource::open_with_optional_limit(
                    path,
                    self.max_document_bytes,
                )?),
            ))
        }
    }

    fn load_document(
        &mut self,
        key: Option<&SessionCacheKey>,
        source: &Arc<DocumentSource>,
    ) -> Result<Arc<Document>, DocsightError> {
        if let (Some(cache), Some(key)) = (self.cache.as_mut(), key) {
            cache.get_or_load_document(key, source)
        } else {
            let semantic = docsight_ingest::ingest_semantic_with_media_policy_and_budget(
                source,
                &self.password,
                docsight_ingest::MediaPolicy::HashAndLoad,
                &self.budget,
            )?;
            match source.format() {
                DocumentFormat::Docx => Ok(Arc::clone(
                    &docsight_layout::layout_docx_with_budget(semantic, &self.budget)?.document,
                )),
                DocumentFormat::Pdf => Ok(Arc::new(semantic)),
            }
        }
    }

    fn load_semantic(
        &mut self,
        key: Option<&SessionCacheKey>,
        source: &Arc<DocumentSource>,
    ) -> Result<Arc<Document>, DocsightError> {
        if let (Some(cache), Some(key)) = (self.cache.as_mut(), key) {
            cache.get_or_load_semantic(key, source)
        } else {
            Ok(Arc::new(
                docsight_ingest::ingest_semantic_with_media_policy_and_budget(
                    source,
                    &self.password,
                    docsight_ingest::MediaPolicy::Skip,
                    &self.budget,
                )?,
            ))
        }
    }

    fn open_prepared<'a>(
        &mut self,
        key: Option<&SessionCacheKey>,
        source: &'a Arc<DocumentSource>,
    ) -> Result<PreparedDocument<'a>, DocsightError> {
        if source.format() == DocumentFormat::Docx
            && let (Some(cache), Some(key)) = (self.cache.as_mut(), key)
        {
            let layout = cache.get_or_load_docx_layout(key, source)?;
            return PreparedDocument::from_laid_out_docx_with_budget(source, layout, &self.budget);
        }
        PreparedDocument::open_with_password_and_budget(source, &self.password, &self.budget)
    }

    fn render_prepared_to_file(
        &mut self,
        key: Option<&SessionCacheKey>,
        source: &Arc<DocumentSource>,
        request: &RenderRequest,
        out: &Path,
    ) -> Result<
        (
            docsight_render::RenderMetadata,
            Vec<Diagnostic>,
            String,
            u64,
        ),
        DocsightError,
    > {
        let prepared = self.open_prepared(key, source)?;
        let temp = crate::create_stage_tempfile(out)?;
        let writer = crate::HashingWriter::new(io::BufWriter::with_capacity(64 * 1024, temp));
        let (metadata, warnings, writer) = render_prepared_to_writer(&prepared, request, writer)?;
        let (buf, sha256, bytes) = writer.finish().map_err(|source| DocsightError::Io {
            path: out.to_path_buf(),
            source,
        })?;
        let temp = buf.into_inner().map_err(|err| DocsightError::Io {
            path: out.to_path_buf(),
            source: err.into_error(),
        })?;
        crate::commit_staged_file(out, temp)?;
        Ok((metadata, warnings, sha256, bytes))
    }

    fn validate_and_reserve_artifact_output(
        &mut self,
        source: &Path,
        out: &Path,
    ) -> Result<(), DocsightError> {
        if std::env::var_os(docsight_core::SANDBOX_ARTIFACT_STAGE_ENV).is_some() {
            return Ok(());
        }
        docsight_core::validate_artifact_paths(&[source], &[out])?;
        let key = canonical_output_key(out);
        if !self.written_outputs.insert(key) {
            return Err(DocsightError::InvalidArgument {
                message: format!("artifact outputs must be distinct: {}", out.display()),
            });
        }
        Ok(())
    }
}

struct OpSuccess {
    value: Value,
    warnings: Vec<Diagnostic>,
}

fn cache_budget_bytes() -> Option<usize> {
    std::env::var_os(docsight_worker::SANDBOX_POLICY_ENV)
        .and_then(|value| value.into_string().ok())
        .and_then(|json| serde_json::from_str::<docsight_worker::SandboxPolicy>(&json).ok())
        .and_then(|policy| policy.max_memory_bytes)
        .and_then(|limit| usize::try_from((limit / 2).max(1)).ok())
}

pub(crate) fn run_batch(cli: &crate::Cli) -> Result<(), DocsightError> {
    let primary = cli
        .password_file
        .as_deref()
        .map(crate::read_pdf_password)
        .transpose()?;
    let before = cli
        .password_before_file
        .as_deref()
        .map(crate::read_pdf_password)
        .transpose()?;
    let after = cli
        .password_after_file
        .as_deref()
        .map(crate::read_pdf_password)
        .transpose()?;
    let password = primary
        .as_ref()
        .map_or_else(Vec::new, |p| p.as_bytes().to_vec());
    let before_password = before
        .as_ref()
        .map_or_else(Vec::new, |p| p.as_bytes().to_vec());
    let after_password = after
        .as_ref()
        .map_or_else(Vec::new, |p| p.as_bytes().to_vec());
    let external_font_dir =
        cli.font_dir.is_some() || std::env::var_os(docsight_layout::FONT_DIR_ENV).is_some();
    let budget = cli.resource_budget()?;
    let cache = password.is_empty().then(|| {
        SessionCache::new(cache_budget_bytes(), external_font_dir).with_budget(budget.clone())
    });
    let mut ctx = BatchContext {
        cache,
        password,
        before_password,
        after_password,
        max_document_bytes: budget.max_document_bytes,
        budget,
        default_warning_mode: cli.warning_mode.into(),
        written_outputs: BTreeSet::new(),
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|source| DocsightError::Io {
                path: PathBuf::from("<stdin>"),
                source,
            })?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = process_line(trimmed, &mut ctx);
        if let Some(cache) = ctx.cache.as_mut() {
            let _ = cache.evict_under_pressure();
        }
        serde_json::to_writer(&mut writer, &response).map_err(crate::output_serialization_error)?;
        writer
            .write_all(b"\n")
            .and_then(|()| writer.flush())
            .map_err(crate::stdout_error)?;
    }
    Ok(())
}

fn process_line(trimmed: &str, ctx: &mut BatchContext) -> Value {
    let parsed: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(error) => {
            return error_line(
                Value::Null,
                &DocsightError::InvalidArgument {
                    message: format!("malformed batch JSON line: {error}"),
                },
            );
        }
    };
    let Some(obj) = parsed.as_object() else {
        return error_line(
            Value::Null,
            &DocsightError::InvalidArgument {
                message: "batch operation must be a JSON object".to_owned(),
            },
        );
    };
    let id = obj.get("id").cloned().unwrap_or(Value::Null);
    let Some(command) = obj.get("command").and_then(Value::as_str) else {
        return error_line(
            id,
            &DocsightError::InvalidArgument {
                message: "batch operation requires a string 'command' field".to_owned(),
            },
        );
    };
    let args = match obj.get("args") {
        None => json!({}),
        Some(value) if value.is_object() => value.clone(),
        Some(_) => {
            return error_line(
                id,
                &DocsightError::InvalidArgument {
                    message: "batch operation 'args' must be a JSON object".to_owned(),
                },
            );
        }
    };
    let warning_mode = match parse_warning_mode(&args, ctx.default_warning_mode) {
        Ok(mode) => mode,
        Err(error) => return error_line(id, &error),
    };
    match execute_operation(command, &args, ctx, warning_mode) {
        Ok(output) => match format_warnings_json(&output.warnings, warning_mode) {
            Ok(warnings) => json!({
                "id": id,
                "ok": true,
                "result": output.value,
                "warnings": warnings
            }),
            Err(error) => error_line(id, &error),
        },
        Err(error) => error_line(id, &error),
    }
}

fn error_line(id: Value, error: &DocsightError) -> Value {
    let envelope = AgentErrorEnvelope::from_error(error);
    json!({
        "id": id,
        "ok": false,
        "error": envelope.error,
        "exit_code": error.exit_code()
    })
}

fn execute_operation(
    command: &str,
    args: &Value,
    ctx: &mut BatchContext,
    warning_mode: WarningMode,
) -> Result<OpSuccess, DocsightError> {
    let limits = parse_limits(args, warning_mode)?;
    match command {
        "inspect" => op_inspect(args, ctx),
        "text" => op_text(args, ctx, &limits),
        "outline" => op_outline(args, ctx, &limits),
        "tables" => op_tables(args, ctx, &limits),
        "table" => op_table(args, ctx),
        "page" => op_page(args, ctx, &limits),
        "images" => op_images(args, ctx, &limits),
        "links" => op_links(args, ctx, &limits),
        "find" => op_find(args, ctx, &limits),
        "query" => op_query(args, ctx, &limits),
        "hit" => op_hit(args, ctx),
        "coverage" => op_coverage(args, ctx),
        "evidence" => op_evidence(args, ctx),
        "explain" => op_explain(args, ctx),
        "overview" => op_overview(args, ctx, &limits),
        "focus" => op_focus(args, ctx, &limits),
        "peek" => op_peek(args, ctx, &limits),
        "context" => op_context(args, ctx, &limits),
        "resolve" => op_resolve(args, ctx, &limits),
        "render" => op_render(args, ctx),
        "crop" => op_crop(args, ctx),
        "contact-sheet" => op_contact_sheet(args, ctx),
        "bundle" => op_bundle(args, ctx),
        "verify" => op_verify(args, ctx),
        "replay" => op_replay(args, ctx),
        "fingerprint" => op_fingerprint(args, ctx),
        "diff" => op_diff(args, ctx),
        other => Err(DocsightError::InvalidArgument {
            message: format!("unsupported batch command '{other}'"),
        }),
    }
}

fn op_inspect(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let (key, source) = ctx.open_source(&path)?;
    let document = ctx.load_document(key.as_ref(), &source)?;
    let (result, warnings) = crate::inspect_result_from_document(&source, &document)?;
    Ok(OpSuccess {
        value: serde_json::to_value(result).map_err(crate::output_serialization_error)?,
        warnings,
    })
}

fn op_text(
    args: &Value,
    ctx: &mut BatchContext,
    limits: &QueryLimits,
) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let (key, source) = ctx.open_source_semantic(&path)?;
    let document = ctx.load_semantic(key.as_ref(), &source)?;
    let blocks = crate::text_records(&document);
    let value = apply_op_collection(&blocks, limits, "text", &source, |slice| {
        Ok(json!({ "blocks": slice }))
    })?;
    Ok(OpSuccess {
        value,
        warnings: document.warnings.clone(),
    })
}

fn op_outline(
    args: &Value,
    ctx: &mut BatchContext,
    limits: &QueryLimits,
) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let (key, source) = ctx.open_source_semantic(&path)?;
    let document = ctx.load_semantic(key.as_ref(), &source)?;
    let headings = crate::document_outline(&document);
    let value = apply_op_collection(&headings, limits, "outline", &source, |slice| {
        Ok(json!({ "headings": slice }))
    })?;
    Ok(OpSuccess {
        value,
        warnings: document.warnings.clone(),
    })
}

fn op_tables(
    args: &Value,
    ctx: &mut BatchContext,
    limits: &QueryLimits,
) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let semantic_only = optional_bool(args, "semantic_only")?.unwrap_or(false);
    let (source, document, tables_res) = if semantic_only {
        let (key, source) = ctx.open_source_semantic(&path)?;
        let document = ctx.load_semantic(key.as_ref(), &source)?;
        let tables_res = crate::document_tables_semantic(&document, &source);
        (source, document, tables_res)
    } else {
        let (key, source) = ctx.open_source(&path)?;
        let document = ctx.load_document(key.as_ref(), &source)?;
        let tables_res = crate::document_tables(&document, &source);
        (source, document, tables_res)
    };
    let page_fidelity = serde_json::to_value(&tables_res.page_fidelity)
        .map_err(crate::output_serialization_error)?;
    let geometry_status = tables_res.geometry_status;
    let value = apply_op_collection(&tables_res.tables, limits, "tables", &source, |slice| {
        let mut obj = json!({
            "tables": slice,
            "page_fidelity": page_fidelity
        });
        if let Some(status) = geometry_status
            && let Some(map) = obj.as_object_mut()
        {
            map.insert("geometry_status".to_owned(), json!(status));
        }
        Ok(obj)
    })?;
    Ok(OpSuccess {
        value,
        warnings: document.warnings.clone(),
    })
}

fn op_table(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let object_id = required_str(args, "object")?;
    let format = args
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("markdown");
    let semantic_only = optional_bool(args, "semantic_only")?.unwrap_or(false);
    let use_semantic = semantic_only || format != "json";
    let (source, document) = if use_semantic {
        let (key, source) = ctx.open_source_semantic(&path)?;
        let document = ctx.load_semantic(key.as_ref(), &source)?;
        (source, document)
    } else {
        let (key, source) = ctx.open_source(&path)?;
        let document = ctx.load_document(key.as_ref(), &source)?;
        (source, document)
    };
    let target = document
        .tables()
        .find(|(block, _)| block.id.to_string() == object_id)
        .map(|(_, table)| table)
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: object_id.to_owned(),
        })?;
    let value = match format {
        "json" => {
            let mut bytes = Vec::new();
            write_table_json(
                target,
                use_semantic && source.format() == DocumentFormat::Docx,
                &mut bytes,
            )?;
            serde_json::from_slice(&bytes).map_err(crate::output_serialization_error)?
        }
        "markdown" => {
            let mut content = String::new();
            write_table_markdown(target, &mut content)?;
            json!({
                "format": "markdown",
                "object_id": object_id,
                "rows": target.rows,
                "columns": target.columns,
                "content": content
            })
        }
        "csv" => {
            let mut content = String::new();
            write_table_csv(target, &mut content)?;
            json!({
                "format": "csv",
                "object_id": object_id,
                "rows": target.rows,
                "columns": target.columns,
                "content": content
            })
        }
        "tsv" => {
            let mut content = String::new();
            write_table_tsv(target, &mut content)?;
            json!({
                "format": "tsv",
                "object_id": object_id,
                "rows": target.rows,
                "columns": target.columns,
                "content": content
            })
        }
        "html" => {
            let mut content = String::new();
            write_table_html(target, &mut content)?;
            json!({
                "format": "html",
                "object_id": object_id,
                "rows": target.rows,
                "columns": target.columns,
                "content": content
            })
        }
        other => {
            return Err(DocsightError::InvalidArgument {
                message: format!(
                    "unsupported table format '{other}'; expected json, markdown, csv, tsv, or html"
                ),
            });
        }
    };
    Ok(OpSuccess {
        value,
        warnings: document.warnings.clone(),
    })
}

fn op_images(
    args: &Value,
    ctx: &mut BatchContext,
    limits: &QueryLimits,
) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let semantic_only = optional_bool(args, "semantic_only")?.unwrap_or(false);
    let (source, document) = if semantic_only {
        let (key, source) = ctx.open_source_semantic(&path)?;
        let document = ctx.load_semantic(key.as_ref(), &source)?;
        (source, document)
    } else {
        let (key, source) = ctx.open_source(&path)?;
        let document = ctx.load_document(key.as_ref(), &source)?;
        (source, document)
    };
    let geometry_status =
        (semantic_only && source.format() == DocumentFormat::Docx).then_some("semantic_only");
    let images = crate::document_images(&document);
    let value = apply_op_collection(&images, limits, "images", &source, |slice| {
        let mut obj = json!({ "images": slice });
        if let Some(status) = geometry_status
            && let Some(map) = obj.as_object_mut()
        {
            map.insert("geometry_status".to_owned(), json!(status));
        }
        Ok(obj)
    })?;
    Ok(OpSuccess {
        value,
        warnings: document.warnings.clone(),
    })
}

fn op_links(
    args: &Value,
    ctx: &mut BatchContext,
    limits: &QueryLimits,
) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let semantic_only = optional_bool(args, "semantic_only")?.unwrap_or(false);
    let (source, document) = if semantic_only {
        let (key, source) = ctx.open_source_semantic(&path)?;
        let document = ctx.load_semantic(key.as_ref(), &source)?;
        (source, document)
    } else {
        let (key, source) = ctx.open_source(&path)?;
        let document = ctx.load_document(key.as_ref(), &source)?;
        (source, document)
    };
    let geometry_status =
        (semantic_only && source.format() == DocumentFormat::Docx).then_some("semantic_only");
    let links = crate::document_links(&document);
    let value = apply_op_collection(&links, limits, "links", &source, |slice| {
        let mut obj = json!({ "links": slice });
        if let Some(status) = geometry_status
            && let Some(map) = obj.as_object_mut()
        {
            map.insert("geometry_status".to_owned(), json!(status));
        }
        Ok(obj)
    })?;
    Ok(OpSuccess {
        value,
        warnings: document.warnings.clone(),
    })
}

fn op_find(
    args: &Value,
    ctx: &mut BatchContext,
    limits: &QueryLimits,
) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let pattern = required_str(args, "pattern")?;
    let regex = optional_bool(args, "regex")?.unwrap_or(false);
    let ignore_case = optional_bool(args, "ignore_case")?.unwrap_or(false);
    let pages = parse_optional_pages(args.get("pages").and_then(Value::as_str))?;
    let bbox = match args.get("bbox").and_then(Value::as_str) {
        Some(raw) => Some(
            crate::parse_bbox(raw).map_err(|message| DocsightError::InvalidArgument { message })?,
        ),
        None => None,
    };
    let kinds = parse_find_kinds(args.get("kind"))?;
    let (key, source) = ctx.open_source(&path)?;
    let document = ctx.load_document(key.as_ref(), &source)?;
    let request = FindRequest {
        pattern: pattern.to_owned(),
        mode: if regex {
            FindMode::Regex
        } else {
            FindMode::Literal
        },
        ignore_case,
        kinds,
        pages: pages.map(|p| (p.start, p.end)),
        region: bbox,
    };
    let result =
        docsight_search::find_with_limit(&document, &request, ctx.budget.bounded_find_matches())?;
    let base_val = serde_json::to_value(&result).map_err(crate::output_serialization_error)?;
    let value = apply_op_collection(&result.matches, limits, "find", &source, |slice| {
        let mut obj = base_val.clone();
        if let Some(map) = obj.as_object_mut() {
            map.insert(
                "matches".to_owned(),
                serde_json::to_value(slice).map_err(crate::output_serialization_error)?,
            );
        }
        Ok(obj)
    })?;
    Ok(OpSuccess {
        value,
        warnings: document.warnings.clone(),
    })
}

fn op_overview(
    args: &Value,
    ctx: &mut BatchContext,
    limits: &QueryLimits,
) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let (key, source) = ctx.open_source(&path)?;
    let document = ctx.load_document(key.as_ref(), &source)?;
    let overview = docsight_search::overview(&document)?;
    let base_val = serde_json::to_value(&overview).map_err(crate::output_serialization_error)?;
    let value = apply_op_collection(&overview.landmarks, limits, "overview", &source, |slice| {
        let mut obj = base_val.clone();
        if let Some(map) = obj.as_object_mut() {
            map.insert(
                "landmarks".to_owned(),
                serde_json::to_value(slice).map_err(crate::output_serialization_error)?,
            );
        }
        Ok(obj)
    })?;
    Ok(OpSuccess {
        value,
        warnings: document.warnings.clone(),
    })
}

fn op_focus(
    args: &Value,
    ctx: &mut BatchContext,
    limits: &QueryLimits,
) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let target = args.get("target").and_then(Value::as_str);
    let pages = parse_optional_pages(args.get("pages").and_then(Value::as_str))?;
    let related = optional_bool(args, "related")?.unwrap_or(false);
    let (key, source) = ctx.open_source(&path)?;
    let document = ctx.load_document(key.as_ref(), &source)?;
    let viewport = match (target, pages) {
        (Some(obj), None) => docsight_search::focus_object(&document, obj, related)?,
        (None, Some(range)) => docsight_search::focus_pages(&document, range)?,
        _ => {
            return Err(DocsightError::InvalidArgument {
                message: "focus requires either 'target' or 'pages', not both".to_owned(),
            });
        }
    };
    let base_val = serde_json::to_value(&viewport).map_err(crate::output_serialization_error)?;
    let value = apply_op_collection(&viewport.objects, limits, "focus", &source, |slice| {
        let mut obj = base_val.clone();
        if let Some(map) = obj.as_object_mut() {
            map.insert(
                "objects".to_owned(),
                serde_json::to_value(slice).map_err(crate::output_serialization_error)?,
            );
        }
        Ok(obj)
    })?;
    Ok(OpSuccess {
        value,
        warnings: document.warnings.clone(),
    })
}

fn op_peek(
    args: &Value,
    ctx: &mut BatchContext,
    limits: &QueryLimits,
) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let page = optional_u32(args, "page")?;
    let pages = parse_optional_pages(args.get("pages").and_then(Value::as_str))?;
    let object = args.get("object").and_then(Value::as_str);
    let section = optional_u32(args, "section")?;
    let related = optional_bool(args, "related")?.unwrap_or(false);
    let (key, source) = ctx.open_source(&path)?;
    let document = ctx.load_document(key.as_ref(), &source)?;
    let result = match (page, pages, object, section) {
        (Some(p), None, None, None) => {
            docsight_search::peek_pages(&document, PageRange { start: p, end: p })?
        }
        (None, Some(range), None, None) => docsight_search::peek_pages(&document, range)?,
        (None, None, Some(obj), None) => docsight_search::peek_object(&document, obj, related)?,
        (None, None, None, Some(sec)) => docsight_search::peek_section(&document, sec)?,
        _ => {
            return Err(DocsightError::InvalidArgument {
                message: "peek requires exactly one of 'page', 'pages', 'object', or 'section'"
                    .to_owned(),
            });
        }
    };
    let base_val = serde_json::to_value(&result).map_err(crate::output_serialization_error)?;
    let value = apply_op_collection(&result.objects, limits, "peek", &source, |slice| {
        let mut obj = base_val.clone();
        if let Some(map) = obj.as_object_mut() {
            map.insert(
                "objects".to_owned(),
                serde_json::to_value(slice).map_err(crate::output_serialization_error)?,
            );
        }
        Ok(obj)
    })?;
    Ok(OpSuccess {
        value,
        warnings: document.warnings.clone(),
    })
}

fn op_resolve(
    args: &Value,
    ctx: &mut BatchContext,
    limits: &QueryLimits,
) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let text = required_str(args, "text")?;
    let kind = parse_optional_semantic_kind(args.get("kind").and_then(Value::as_str))?;
    let pages = parse_optional_pages(args.get("pages").and_then(Value::as_str))?;
    let (key, source) = ctx.open_source(&path)?;
    let document = ctx.load_document(key.as_ref(), &source)?;
    let resolved = docsight_search::resolve(&document, text, kind, pages)?;
    let base_val = serde_json::to_value(&resolved).map_err(crate::output_serialization_error)?;
    let value = apply_op_collection(&resolved.candidates, limits, "resolve", &source, |slice| {
        let mut obj = base_val.clone();
        if let Some(map) = obj.as_object_mut() {
            map.insert(
                "candidates".to_owned(),
                serde_json::to_value(slice).map_err(crate::output_serialization_error)?,
            );
        }
        Ok(obj)
    })?;
    Ok(OpSuccess {
        value,
        warnings: document.warnings.clone(),
    })
}

fn op_render(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let out = required_path(args, "out")?;
    ctx.validate_and_reserve_artifact_output(&path, &out)?;
    let page = optional_u32(args, "page")?;
    let bbox = match args.get("bbox").and_then(Value::as_str) {
        Some(raw) => Some(
            crate::parse_bbox(raw).map_err(|message| DocsightError::InvalidArgument { message })?,
        ),
        None => None,
    };
    let object = args.get("object").and_then(Value::as_str);
    let dpi = parse_dpi(args, "dpi", 144)?;
    let target = match (object, page, bbox) {
        (Some(id), None, None) => RenderTarget::Object { id: id.to_owned() },
        (None, Some(p), Some(rect)) => RenderTarget::Region {
            page: p,
            bbox: rect,
        },
        (None, Some(p), None) => RenderTarget::Page { page: p },
        _ => {
            return Err(DocsightError::InvalidArgument {
                message: "render requires either 'object', or 'page' with optional 'bbox'"
                    .to_owned(),
            });
        }
    };
    let (key, source) = ctx.open_source(&path)?;
    let request = RenderRequest { target, dpi };
    let (metadata, warnings, output_sha256, output_bytes) =
        ctx.render_prepared_to_file(key.as_ref(), &source, &request, &out)?;
    let output_path = utf8_path(&out, "output")?;
    let value = json!({
        "page": metadata.page,
        "dpi": metadata.dpi,
        "bbox": metadata.bbox,
        "width_px": metadata.width_px,
        "height_px": metadata.height_px,
        "media_type": "image/png",
        "output_path": output_path,
        "output_sha256": output_sha256,
        "output_bytes": output_bytes
    });
    Ok(OpSuccess { value, warnings })
}

fn op_page(
    args: &Value,
    ctx: &mut BatchContext,
    limits: &QueryLimits,
) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let page = optional_u32(args, "page")?.ok_or_else(|| DocsightError::InvalidArgument {
        message: "missing required integer argument 'page'".to_owned(),
    })?;
    let (key, source) = ctx.open_source(&path)?;
    let document = ctx.load_document(key.as_ref(), &source)?;
    let (spans, overlays) = crate::page_spans_and_overlays(&document, page)?;
    let target_page = document
        .page(page)
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: format!("page {page}"),
        })?;
    let page_fidelity = docsight_core::page_fidelity(&document, Some(page));
    let number = target_page.number;
    let width_pt = target_page.width_pt;
    let height_pt = target_page.height_pt;
    #[derive(Clone, Serialize)]
    enum PageItem {
        Span(crate::PageSpanRecord),
        Overlay(crate::PageOverlayRecord),
    }
    let items: Vec<PageItem> = spans
        .into_iter()
        .map(PageItem::Span)
        .chain(overlays.into_iter().map(PageItem::Overlay))
        .collect();
    let scope = crate::continuation_scope("page", &page.to_string());
    let value = apply_op_collection(&items, limits, &scope, &source, |bounded| {
        let mut bounded_spans = Vec::new();
        let mut bounded_overlays = Vec::new();
        for item in bounded {
            match item {
                PageItem::Span(span) => bounded_spans.push(span),
                PageItem::Overlay(overlay) => bounded_overlays.push(overlay),
            }
        }
        serde_json::to_value(crate::PageResult {
            number,
            width_pt,
            height_pt,
            spans: bounded_spans,
            overlays: bounded_overlays,
            page_fidelity: page_fidelity.clone(),
        })
        .map_err(crate::output_serialization_error)
    })?;
    Ok(OpSuccess {
        value,
        warnings: document.warnings.clone(),
    })
}

fn op_context(
    args: &Value,
    ctx: &mut BatchContext,
    limits: &QueryLimits,
) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let object = args.get("object").and_then(Value::as_str);
    let find = args.get("find").and_then(Value::as_str);
    let kind = parse_optional_semantic_kind(args.get("kind").and_then(Value::as_str))?;
    let includes = parse_context_includes(args.get("include"))?;
    let (key, source) = ctx.open_source(&path)?;
    let document = ctx.load_document(key.as_ref(), &source)?;
    let (result, warnings) = crate::evaluate_context(
        &document,
        &source,
        object,
        find,
        kind,
        &includes,
        &ctx.password,
        &ctx.budget,
    )?;
    let base_val = serde_json::to_value(&result).map_err(crate::output_serialization_error)?;
    let scope_input = serde_json::to_string(&json!({
        "object": object,
        "find": find,
        "kind": kind,
        "include": includes
    }))
    .map_err(crate::output_serialization_error)?;
    let scope = crate::continuation_scope("context", &scope_input);
    let value = apply_op_collection(&result.candidates, limits, &scope, &source, |slice| {
        let mut obj = base_val.clone();
        if let Some(map) = obj.as_object_mut() {
            map.insert(
                "candidates".to_owned(),
                serde_json::to_value(slice).map_err(crate::output_serialization_error)?,
            );
        }
        Ok(obj)
    })?;
    Ok(OpSuccess { value, warnings })
}

fn op_query(
    args: &Value,
    ctx: &mut BatchContext,
    limits: &QueryLimits,
) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let expression = required_str(args, "expression")?;
    let (key, source) = ctx.open_source(&path)?;
    let document = ctx.load_document(key.as_ref(), &source)?;
    let execution = execute_spatial_query(&document, expression)?;
    let mut warnings = document.warnings.clone();
    warnings.extend(execution.warnings);
    let result = execution.result;
    let base_val = serde_json::to_value(&result).map_err(crate::output_serialization_error)?;
    let scope = crate::continuation_scope("query", expression);
    let value = apply_op_collection(&result.matches, limits, &scope, &source, |slice| {
        let mut obj = base_val.clone();
        if let Some(map) = obj.as_object_mut() {
            map.insert(
                "matches".to_owned(),
                serde_json::to_value(slice).map_err(crate::output_serialization_error)?,
            );
        }
        Ok(obj)
    })?;
    Ok(OpSuccess { value, warnings })
}

fn op_hit(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let page = optional_u32(args, "page")?.ok_or_else(|| DocsightError::InvalidArgument {
        message: "missing required integer argument 'page'".to_owned(),
    })?;
    if page == 0 {
        return Err(DocsightError::InvalidArgument {
            message: "page numbers are 1-based".to_owned(),
        });
    }
    let point = args.get("point").and_then(Value::as_str);
    let bbox = args.get("bbox").and_then(Value::as_str);
    let query = match (point, bbox) {
        (Some(pt), None) => {
            let (x, y) = crate::parse_point(pt)?;
            HitQuery::Point(x, y)
        }
        (None, Some(bb)) => {
            let rect = crate::parse_bbox(bb)
                .map_err(|message| DocsightError::InvalidArgument { message })?;
            HitQuery::BBox(rect)
        }
        (Some(_), Some(_)) => {
            return Err(DocsightError::InvalidArgument {
                message: "cannot provide both 'point' and 'bbox'".to_owned(),
            });
        }
        (None, None) => {
            return Err(DocsightError::InvalidArgument {
                message: "hit requires either 'point' or 'bbox'".to_owned(),
            });
        }
    };
    let (key, source) = ctx.open_source(&path)?;
    let document = ctx.load_document(key.as_ref(), &source)?;
    let result = docsight_render::hit_test(&document, page, &query)?;
    Ok(OpSuccess {
        value: serde_json::to_value(result).map_err(crate::output_serialization_error)?,
        warnings: document.warnings.clone(),
    })
}

fn op_coverage(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let page = optional_u32(args, "page")?;
    if page == Some(0) {
        return Err(DocsightError::InvalidArgument {
            message: "page numbers are 1-based".to_owned(),
        });
    }
    let regions = optional_bool(args, "regions")?.unwrap_or(false);
    let (key, source) = ctx.open_source(&path)?;
    let document = ctx.load_document(key.as_ref(), &source)?;
    let prepared = ctx.open_prepared(key.as_ref(), &source)?;
    let glyph_coverage = glyph_coverage_prepared(&prepared)?;
    let report = compute_coverage(&document, &source, page, regions, glyph_coverage)?;
    Ok(OpSuccess {
        value: serde_json::to_value(report).map_err(crate::output_serialization_error)?,
        warnings: document.warnings.clone(),
    })
}

fn op_evidence(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let object = required_str(args, "object")?;
    let render_dpi = parse_dpi(args, "render_dpi", crate::DEFAULT_EVIDENCE_RENDER_DPI)?;
    let (key, source) = ctx.open_source(&path)?;
    let document = ctx.load_document(key.as_ref(), &source)?;
    let object_id = ObjectId::from_raw(object).map_err(|_| DocsightError::ObjectNotFound {
        object: object.to_owned(),
    })?;
    let mut warnings = document.warnings.clone();
    let request = RenderRequest {
        target: RenderTarget::Object {
            id: object.to_owned(),
        },
        dpi: render_dpi,
    };
    let prepared = ctx.open_prepared(key.as_ref(), &source)?;
    let render_fingerprint =
        match render_prepared_to_writer(&prepared, &request, crate::HashingWriter::new(io::sink()))
        {
            Ok((_, rendered_warnings, hasher)) => {
                warnings.extend(rendered_warnings);
                hasher.finish().ok().map(|(_, hex, _)| hex)
            }
            Err(error) => {
                let error_code = error.diagnostic().code;
                warnings.push(Diagnostic {
                    code: "RENDER_FINGERPRINT_UNAVAILABLE".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "render fingerprint was not computed for {object} ({error_code}): {error}"
                    ),
                    effect: "visual provenance for this object is missing".to_owned(),
                    object: Some(object_id),
                    page: None,
                    occurrences: None,
                });
                None
            }
        };
    let glyph_coverage = glyph_coverage_prepared(&prepared)?;
    let record = compute_evidence(
        &document,
        &source,
        &object_id,
        render_fingerprint,
        glyph_coverage,
    )?;
    Ok(OpSuccess {
        value: serde_json::to_value(record).map_err(crate::output_serialization_error)?,
        warnings: docsight_agent::consolidate_warnings(&warnings),
    })
}

fn op_explain(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let object = required_str(args, "object")?;
    let layout = optional_bool(args, "layout")?.unwrap_or(false);
    let (key, source) = ctx.open_source(&path)?;
    let prepared = ctx.open_prepared(key.as_ref(), &source)?;
    let (result, warnings) = crate::explain::build_explain_result(&prepared, object, layout)?;
    Ok(OpSuccess {
        value: serde_json::to_value(result).map_err(crate::output_serialization_error)?,
        warnings,
    })
}

fn op_crop(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let out = required_path(args, "out")?;
    ctx.validate_and_reserve_artifact_output(&path, &out)?;
    let page = optional_u32(args, "page")?;
    let bbox = match args.get("bbox").and_then(Value::as_str) {
        Some(raw) => Some(
            crate::parse_bbox(raw).map_err(|message| DocsightError::InvalidArgument { message })?,
        ),
        None => None,
    };
    let object = args.get("object").and_then(Value::as_str);
    let dpi = parse_dpi(args, "dpi", 144)?;
    let target = crate::resolve_crop_target(page, bbox, object)?;
    let (key, source) = ctx.open_source(&path)?;
    let request = RenderRequest { target, dpi };
    let (metadata, warnings, output_sha256, output_bytes) =
        ctx.render_prepared_to_file(key.as_ref(), &source, &request, &out)?;
    let output_path = utf8_path(&out, "output")?;
    let value = json!({
        "page": metadata.page,
        "dpi": metadata.dpi,
        "bbox": metadata.bbox,
        "width_px": metadata.width_px,
        "height_px": metadata.height_px,
        "media_type": "image/png",
        "output_path": output_path,
        "output_sha256": output_sha256,
        "output_bytes": output_bytes
    });
    Ok(OpSuccess { value, warnings })
}

fn op_contact_sheet(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let out = required_path(args, "out")?;
    ctx.validate_and_reserve_artifact_output(&path, &out)?;
    let pages_raw = required_str(args, "pages")?;
    let pages = crate::parse_contact_sheet_pages(pages_raw, ctx.budget.max_contact_sheet_pages)
        .map_err(|message| DocsightError::InvalidArgument { message })?;
    let dpi = parse_dpi(args, "dpi", CONTACT_SHEET_DEFAULT_DPI)?;
    let output_path = utf8_path(&out, "output")?;
    let (key, source) = ctx.open_source(&path)?;
    let prepared = ctx.open_prepared(key.as_ref(), &source)?;
    let sheet_temp = crate::create_stage_tempfile(&out)?;
    let sheet_writer =
        crate::HashingWriter::new(io::BufWriter::with_capacity(64 * 1024, sheet_temp));
    let (metadata, warnings, sheet_writer) = contact_sheet_prepared_to_writer(
        &prepared,
        &ContactSheetRequest { pages, dpi },
        ctx.budget.max_contact_sheet_pages,
        sheet_writer,
    )?;
    let (sheet_buf, output_sha256, output_bytes) =
        sheet_writer.finish().map_err(|source| DocsightError::Io {
            path: out.clone(),
            source,
        })?;
    let sheet_temp = sheet_buf.into_inner().map_err(|err| DocsightError::Io {
        path: out.clone(),
        source: err.into_error(),
    })?;
    crate::commit_staged_file(&out, sheet_temp)?;
    let result = crate::ContactSheetResult {
        pages: metadata.pages,
        labels: metadata.labels,
        limits: metadata.limits,
        dpi: metadata.dpi,
        columns: metadata.columns,
        rows: metadata.rows,
        width_px: metadata.width_px,
        height_px: metadata.height_px,
        thumbnail_max_width_px: metadata.thumbnail_max_width_px,
        thumbnail_max_height_px: metadata.thumbnail_max_height_px,
        media_type: metadata.media_type,
        output_path,
        output_sha256,
        output_bytes,
    };
    Ok(OpSuccess {
        value: serde_json::to_value(result).map_err(crate::output_serialization_error)?,
        warnings,
    })
}

fn op_bundle(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let out = required_path(args, "out")?;
    ctx.validate_and_reserve_artifact_output(&path, &out)?;
    let page = optional_u32(args, "page")?;
    let bbox = match args.get("bbox").and_then(Value::as_str) {
        Some(raw) => Some(
            crate::parse_bbox(raw).map_err(|message| DocsightError::InvalidArgument { message })?,
        ),
        None => None,
    };
    let object = args.get("object").and_then(Value::as_str);
    let dpi = parse_dpi(args, "dpi", 144)?;
    let include_crop = optional_bool(args, "include_crop")?.unwrap_or(false);
    let target = crate::resolve_bundle_target(page, bbox, object)?;
    let output_path = utf8_path(&out, "bundle")?;
    let (key, source) = ctx.open_source(&path)?;
    let prepared = ctx.open_prepared(key.as_ref(), &source)?;
    let request = RenderRequest { target, dpi };
    let artifact_limits = ArtifactLimits {
        max_document_bytes: ctx.max_document_bytes,
    };
    let proof = create_proof_bundle_prepared(&prepared, &request, include_crop, artifact_limits)?;
    let mut bundle_temp = crate::create_stage_tempfile(&out)?;
    let temp_path = bundle_temp.path().to_path_buf();
    let written =
        proof.write_to_file_with_limits(bundle_temp.as_file_mut(), &temp_path, artifact_limits)?;
    crate::commit_staged_file(&out, bundle_temp)?;
    let result = crate::BundleResult {
        output_path,
        output_sha256: written.sha256,
        output_bytes: written.bytes,
        target: proof.manifest.trace.target,
        evidence_count: proof.manifest.evidence.len(),
        crop_included: proof.manifest.crop.is_some(),
        trace_display_list_sha256: proof.manifest.trace.display_list.sha256,
        trace_raster_sha256: proof.manifest.trace.raster.sha256,
    };
    Ok(OpSuccess {
        value: serde_json::to_value(result).map_err(crate::output_serialization_error)?,
        warnings: proof.manifest.trace.warnings,
    })
}

fn op_verify(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let bundle_path = required_path(args, "bundle")?;
    let artifact_limits = ArtifactLimits {
        max_document_bytes: ctx.max_document_bytes,
    };
    let bundle = read_proof_bundle_with_limits(&bundle_path, artifact_limits)?;
    let verification = verify_proof_bundle_with_password_and_budget(
        &bundle,
        &ctx.password,
        artifact_limits,
        &ctx.budget,
    )?;
    let result = crate::VerifyResult {
        bundle_name: crate::proof_bundle_name(&bundle_path)?,
        verification,
    };
    Ok(OpSuccess {
        value: serde_json::to_value(result).map_err(crate::output_serialization_error)?,
        warnings: bundle.manifest.trace.warnings,
    })
}

fn op_replay(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let trace_path = required_path(args, "trace")?;
    let verify = optional_bool(args, "verify")?.unwrap_or(false);
    if !verify {
        return Err(DocsightError::InvalidArgument {
            message: "replay requires 'verify': true".to_owned(),
        });
    }
    let trace_label = utf8_path(&trace_path, "trace")?;
    let artifact_limits = ArtifactLimits {
        max_document_bytes: ctx.max_document_bytes,
    };
    let trace = read_trace_with_limits(&trace_path, artifact_limits)?;
    let verification = verify_trace_with_password(&trace, &ctx.password, artifact_limits)?;
    let result = crate::ReplayResult {
        trace_path: trace_label,
        trace_schema: trace.manifest.schema,
        target: trace.manifest.target,
        decision_coverage: trace.manifest.decision_coverage,
        resource_count: trace.manifest.resources.len(),
        glyph_run_count: trace.manifest.glyph_runs.len(),
        table_sizing_decision_count: trace.manifest.table_sizing.len(),
        pagination_decision_count: trace.manifest.pagination.len(),
        display_operation_count: trace.manifest.display_list.operations.len(),
        verification,
    };
    Ok(OpSuccess {
        value: serde_json::to_value(result).map_err(crate::output_serialization_error)?,
        warnings: trace.manifest.warnings,
    })
}

fn op_fingerprint(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let path = required_path(args, "path")?;
    let (_, source) = ctx.open_source_semantic(&path)?;
    let fp = reproduction_fingerprint(&source)?;
    let record = crate::FingerprintRecord {
        file_sha256: source.sha256().to_owned(),
        engine: fp.engine,
        ooxml_engine: fp.ooxml_engine,
        pdf_engine: fp.pdf_engine,
        raster_engine: fp.raster_engine,
        fonts: fp.fonts,
        layout_profile: fp.layout_profile,
        result_fingerprint: fp.result_fingerprint,
    };
    Ok(OpSuccess {
        value: serde_json::to_value(record).map_err(crate::output_serialization_error)?,
        warnings: Vec::new(),
    })
}

fn canonical_output_key(path: &Path) -> PathBuf {
    path.parent()
        .and_then(|parent| {
            let base = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            base.canonicalize().ok()
        })
        .zip(path.file_name())
        .map(|(parent, name)| parent.join(name))
        .unwrap_or_else(|| path.to_path_buf())
}

fn utf8_path(path: &Path, label: &str) -> Result<String, DocsightError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| DocsightError::InvalidArgument {
            message: format!("{label} path must be valid UTF-8 for agent output"),
        })
}

fn parse_dpi(args: &Value, key: &str, default: u16) -> Result<u16, DocsightError> {
    match optional_u32(args, key)? {
        Some(value) if (36..=u32::from(u16::MAX)).contains(&value) => {
            u16::try_from(value).map_err(|_| DocsightError::InvalidArgument {
                message: format!("{key} is out of range"),
            })
        }
        Some(_) => Err(DocsightError::InvalidArgument {
            message: format!("{key} must be between 36 and 65535"),
        }),
        None => Ok(default),
    }
}

fn parse_context_includes(
    raw: Option<&Value>,
) -> Result<Vec<crate::ContextInclude>, DocsightError> {
    match raw {
        Some(Value::Array(items)) => {
            let mut includes = Vec::with_capacity(items.len());
            for item in items {
                let label = item
                    .as_str()
                    .ok_or_else(|| DocsightError::InvalidArgument {
                        message: "include items must be strings".to_owned(),
                    })?;
                let class = match label {
                    "content" => crate::ContextInclude::Content,
                    "neighbors" => crate::ContextInclude::Neighbors,
                    "geometry" => crate::ContextInclude::Geometry,
                    "fidelity" => crate::ContextInclude::Fidelity,
                    "provenance" => crate::ContextInclude::Provenance,
                    "heading" => crate::ContextInclude::Heading,
                    "related" => crate::ContextInclude::Related,
                    other => {
                        return Err(DocsightError::InvalidArgument {
                            message: format!(
                                "unknown include class '{other}'; valid are content, neighbors, geometry, fidelity, provenance, heading, related"
                            ),
                        });
                    }
                };
                includes.push(class);
            }
            Ok(includes)
        }
        Some(_) => Err(DocsightError::InvalidArgument {
            message: "include must be an array of strings".to_owned(),
        }),
        None => Ok(vec![
            crate::ContextInclude::Content,
            crate::ContextInclude::Neighbors,
            crate::ContextInclude::Geometry,
            crate::ContextInclude::Fidelity,
            crate::ContextInclude::Provenance,
            crate::ContextInclude::Heading,
            crate::ContextInclude::Related,
        ]),
    }
}

fn op_diff(args: &Value, ctx: &mut BatchContext) -> Result<OpSuccess, DocsightError> {
    let before = required_path(args, "before")?;
    let after = required_path(args, "after")?;
    let summary_only = optional_bool(args, "summary")?.unwrap_or(false);
    let visual = optional_bool(args, "visual")?.unwrap_or(false);
    let visual_heatmap = optional_bool(args, "visual_heatmap")?.unwrap_or(false);
    let emit_blink_gif = optional_bool(args, "emit_blink_gif")?.unwrap_or(false);
    if (visual_heatmap || emit_blink_gif) && !visual {
        return Err(DocsightError::InvalidArgument {
            message: "visual_heatmap and emit_blink_gif require visual to be true".to_owned(),
        });
    }
    let dpi = parse_dpi(args, "dpi", 144)?;
    let threshold = match optional_u32(args, "threshold")? {
        Some(value) => u8::try_from(value).map_err(|_| DocsightError::InvalidArgument {
            message: "threshold must be between 0 and 255".to_owned(),
        })?,
        None => 8,
    };
    let (_, before_source) = ctx.open_source(&before)?;
    let (_, after_source) = ctx.open_source(&after)?;
    let options = DiffOptions {
        visual,
        dpi,
        threshold,
        emit_visual_artifacts: false,
        visual_heatmap,
        emit_blink_gif,
    };
    let result = diff_documents_with_passwords_and_budget(
        &before_source,
        &after_source,
        &options,
        &ctx.before_password,
        &ctx.after_password,
        &ctx.budget,
    )?;
    let warnings = result.warnings.clone();
    let value = if summary_only {
        serde_json::to_value(&result.summary).map_err(crate::output_serialization_error)?
    } else {
        serde_json::to_value(&result).map_err(crate::output_serialization_error)?
    };
    Ok(OpSuccess { value, warnings })
}

fn apply_op_collection<T, F>(
    items: &[T],
    limits: &QueryLimits,
    command: &str,
    source: &DocumentSource,
    wrap: F,
) -> Result<Value, DocsightError>
where
    T: Clone + Serialize,
    F: Fn(Vec<T>) -> Result<Value, DocsightError>,
{
    let has_limits = limits.max_items.is_some()
        || limits.continue_token.is_some()
        || limits.budget_bytes.is_some()
        || limits.budget_profile.is_some()
        || limits.select.is_some()
        || limits.text_limit.is_some();
    if !has_limits {
        return wrap(items.to_vec());
    }
    let envelope = apply_bounded_collection(items, limits, command, source, Vec::new(), wrap)?;
    let mut val = envelope.result;
    if let Some(obj) = val.as_object_mut() {
        if envelope.limits.truncated {
            obj.insert("truncated".to_owned(), json!(true));
        }
        if let Some(token) = envelope.limits.continuation_token {
            obj.insert("continuation_token".to_owned(), json!(token));
        }
        if envelope.limits.text_truncated {
            obj.insert("text_truncated".to_owned(), json!(true));
        }
        if let Some(projection) = envelope.limits.projection {
            obj.insert(
                "projection".to_owned(),
                serde_json::to_value(projection).map_err(crate::output_serialization_error)?,
            );
        }
    }
    Ok(val)
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, DocsightError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && !value.contains('\0'))
        .ok_or_else(|| DocsightError::InvalidArgument {
            message: format!("missing or invalid string argument '{key}'"),
        })
}

fn required_path(args: &Value, key: &str) -> Result<PathBuf, DocsightError> {
    Ok(PathBuf::from(required_str(args, key)?))
}

fn optional_bool(args: &Value, key: &str) -> Result<Option<bool>, DocsightError> {
    match args.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| DocsightError::InvalidArgument {
                message: format!("argument '{key}' must be a boolean"),
            }),
    }
}

fn optional_u32(args: &Value, key: &str) -> Result<Option<u32>, DocsightError> {
    match args.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| DocsightError::InvalidArgument {
                message: format!("argument '{key}' must be a non-negative integer"),
            }),
    }
}

fn optional_usize(args: &Value, key: &str) -> Result<Option<usize>, DocsightError> {
    match args.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .filter(|v| *v > 0)
            .map(Some)
            .ok_or_else(|| DocsightError::InvalidArgument {
                message: format!("argument '{key}' must be a positive integer"),
            }),
    }
}

fn parse_warning_mode(args: &Value, default: WarningMode) -> Result<WarningMode, DocsightError> {
    match args.get("warning_mode") {
        None => Ok(default),
        Some(value) => match value.as_str() {
            Some("full") => Ok(WarningMode::Full),
            Some("summary") => Ok(WarningMode::Summary),
            Some("codes") => Ok(WarningMode::Codes),
            _ => Err(DocsightError::InvalidArgument {
                message: "warning_mode must be 'full', 'summary', or 'codes'".to_owned(),
            }),
        },
    }
}

fn parse_limits(args: &Value, warning_mode: WarningMode) -> Result<QueryLimits, DocsightError> {
    let max_items = optional_usize(args, "max_items")?;
    let max_bytes = optional_usize(args, "max_bytes")?;
    let text_limit = optional_usize(args, "text_limit")?;
    let budget_bytes = optional_usize(args, "budget")?;
    let continue_token = match args.get("continue_token") {
        None => None,
        Some(value) => Some(
            value
                .as_str()
                .ok_or_else(|| DocsightError::InvalidArgument {
                    message: "continue_token must be a string".to_owned(),
                })?
                .to_owned(),
        ),
    };
    let budget_profile = match args.get("budget_profile") {
        None => None,
        Some(value) => match value.as_str() {
            Some("compact") => Some(ProjectionProfile::Compact),
            Some("balanced") => Some(ProjectionProfile::Balanced),
            Some("rich") => Some(ProjectionProfile::Rich),
            _ => {
                return Err(DocsightError::InvalidArgument {
                    message: "budget_profile must be 'compact', 'balanced', or 'rich'".to_owned(),
                });
            }
        },
    };
    let select = match args.get("select") {
        None => None,
        Some(Value::Array(items)) => {
            let mut fields = Vec::with_capacity(items.len());
            for item in items {
                let text = item
                    .as_str()
                    .ok_or_else(|| DocsightError::InvalidArgument {
                        message: "select items must be strings".to_owned(),
                    })?;
                fields.push(text.to_owned());
            }
            Some(fields)
        }
        Some(_) => {
            return Err(DocsightError::InvalidArgument {
                message: "select must be an array of strings".to_owned(),
            });
        }
    };
    Ok(QueryLimits {
        max_bytes,
        max_items,
        text_limit,
        continue_token,
        select,
        budget_bytes,
        budget_profile,
        warning_mode,
    })
}

fn parse_optional_pages(raw: Option<&str>) -> Result<Option<PageRange>, DocsightError> {
    match raw {
        Some(s) => crate::parse_page_range(s)
            .map(Some)
            .map_err(|message| DocsightError::InvalidArgument { message }),
        None => Ok(None),
    }
}

fn parse_find_kinds(raw: Option<&Value>) -> Result<BTreeSet<FindObjectKind>, DocsightError> {
    let mut kinds = BTreeSet::new();
    let Some(value) = raw else {
        return Ok(kinds);
    };
    let items = value
        .as_array()
        .ok_or_else(|| DocsightError::InvalidArgument {
            message: "kind must be an array of strings".to_owned(),
        })?;
    for item in items {
        let label = item
            .as_str()
            .ok_or_else(|| DocsightError::InvalidArgument {
                message: "kind items must be strings".to_owned(),
            })?;
        let kind = match label {
            "paragraph" => FindObjectKind::Paragraph,
            "heading" => FindObjectKind::Heading,
            "list_item" => FindObjectKind::ListItem,
            "table" => FindObjectKind::Table,
            "figure" => FindObjectKind::Figure,
            "shape" => FindObjectKind::Shape,
            "note" => FindObjectKind::Note,
            "unknown" => FindObjectKind::Unknown,
            "table_cell" => FindObjectKind::TableCell,
            "header" => FindObjectKind::Header,
            "footer" => FindObjectKind::Footer,
            "watermark" => FindObjectKind::Watermark,
            "comment_marker" => FindObjectKind::CommentMarker,
            "annotation" => FindObjectKind::Annotation,
            "hyperlink" => FindObjectKind::Hyperlink,
            other => {
                return Err(DocsightError::InvalidArgument {
                    message: format!("unknown find kind '{other}'"),
                });
            }
        };
        kinds.insert(kind);
    }
    Ok(kinds)
}

fn parse_optional_semantic_kind(raw: Option<&str>) -> Result<Option<SemanticKind>, DocsightError> {
    match raw {
        None => Ok(None),
        Some("paragraph") => Ok(Some(SemanticKind::Paragraph)),
        Some("heading") => Ok(Some(SemanticKind::Heading)),
        Some("list_item") => Ok(Some(SemanticKind::ListItem)),
        Some("table") => Ok(Some(SemanticKind::Table)),
        Some("figure") => Ok(Some(SemanticKind::Figure)),
        Some("shape") => Ok(Some(SemanticKind::Shape)),
        Some("note") => Ok(Some(SemanticKind::Note)),
        Some("unknown") => Ok(Some(SemanticKind::Unknown)),
        Some("header") => Ok(Some(SemanticKind::Header)),
        Some("footer") => Ok(Some(SemanticKind::Footer)),
        Some("watermark") => Ok(Some(SemanticKind::Watermark)),
        Some("comment_marker") => Ok(Some(SemanticKind::CommentMarker)),
        Some("annotation") => Ok(Some(SemanticKind::Annotation)),
        Some("table_cell") => Ok(Some(SemanticKind::TableCell)),
        Some("hyperlink") => Ok(Some(SemanticKind::Hyperlink)),
        Some(other) => Err(DocsightError::InvalidArgument {
            message: format!("unknown kind '{other}'"),
        }),
    }
}

fn read_next_bounded_line(
    reader: &mut impl BufRead,
    max_bytes: Option<u64>,
    total: &mut u64,
    line: &mut Vec<u8>,
) -> Result<bool, DocsightError> {
    line.clear();
    loop {
        let buffer = reader.fill_buf().map_err(|source| DocsightError::Io {
            path: PathBuf::from("<stdin>"),
            source,
        })?;
        if buffer.is_empty() {
            return Ok(!line.is_empty());
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let count = newline.unwrap_or(buffer.len());
        let next_total = total
            .checked_add(count as u64)
            .and_then(|v| v.checked_add(u64::from(newline.is_some())))
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "batch stream bytes".to_owned(),
                limit: max_bytes.unwrap_or(u64::MAX),
            })?;
        if let Some(limit) = max_bytes
            && next_total > limit
        {
            return Err(DocsightError::ResourceLimit {
                resource: "batch stream bytes".to_owned(),
                limit,
            });
        }
        line.extend_from_slice(&buffer[..count]);
        *total = next_total;
        reader.consume(count + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(true);
        }
    }
}

enum BatchSlot {
    ParentError(Value),
    Forwarded,
}

struct PreparedSandboxBatch {
    slots: Vec<BatchSlot>,
    forwarded_file: tempfile::NamedTempFile,
    forwarded_count: usize,
    read_paths: Vec<PathBuf>,
    allowed_outputs: Vec<String>,
}

fn prepare_sandbox_batch_streaming(
    reader: &mut impl BufRead,
    max_bytes: Option<u64>,
) -> Result<PreparedSandboxBatch, DocsightError> {
    let mut forwarded_file =
        tempfile::NamedTempFile::new().map_err(|source| DocsightError::Io {
            path: PathBuf::from("<batch-stdin-spool>"),
            source,
        })?;
    let mut slots = Vec::new();
    let mut forwarded_count = 0_usize;
    let mut read_paths = Vec::new();
    let mut accepted_output_paths: BTreeSet<PathBuf> = BTreeSet::new();
    let mut allowed_outputs = Vec::new();
    let mut total = 0_u64;
    let mut raw_line = Vec::new();

    {
        let mut spool = io::BufWriter::new(forwarded_file.as_file_mut());
        while read_next_bounded_line(reader, max_bytes, &mut total, &mut raw_line)? {
            let text =
                std::str::from_utf8(&raw_line).map_err(|_| DocsightError::InvalidArgument {
                    message: "batch stdin must be valid UTF-8".to_owned(),
                })?;
            let line = text.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                slots.push(BatchSlot::Forwarded);
                spool
                    .write_all(line.as_bytes())
                    .and_then(|()| spool.write_all(b"\n"))
                    .map_err(|source| DocsightError::Io {
                        path: PathBuf::from("<batch-stdin-spool>"),
                        source,
                    })?;
                forwarded_count += 1;
                continue;
            };
            let id = value.get("id").cloned().unwrap_or(Value::Null);
            let command = value.get("command").and_then(Value::as_str);
            let args = value.get("args").and_then(Value::as_object);

            let mut source_paths: Vec<PathBuf> = Vec::new();
            if let Some(args) = args {
                for key in ["path", "before", "after", "bundle", "trace"] {
                    if let Some(raw) = args.get(key).and_then(Value::as_str) {
                        let path = Path::new(raw);
                        if path.is_file()
                            && let Ok(canonical) = path.canonicalize()
                        {
                            source_paths.push(canonical);
                        }
                    }
                }
            }

            if matches!(
                command,
                Some("render" | "crop" | "contact-sheet" | "bundle")
            ) && let Some(args) = args
                && let Some(raw_out) = args.get("out").and_then(Value::as_str)
            {
                if raw_out.is_empty() || raw_out.contains('\0') {
                    slots.push(BatchSlot::ParentError(error_line(
                        id,
                        &DocsightError::InvalidArgument {
                            message: "missing or invalid string argument 'out'".to_owned(),
                        },
                    )));
                    continue;
                }
                let candidate_out = PathBuf::from(raw_out);
                let source_refs: Vec<&Path> = source_paths.iter().map(PathBuf::as_path).collect();
                if let Err(error) =
                    docsight_core::validate_artifact_paths(&source_refs, &[candidate_out.as_path()])
                {
                    slots.push(BatchSlot::ParentError(error_line(id, &error)));
                    continue;
                }
                let canonical_key = canonical_output_key(&candidate_out);
                if accepted_output_paths.contains(&canonical_key) {
                    let error = DocsightError::InvalidArgument {
                        message: format!(
                            "artifact outputs must be distinct: {}",
                            candidate_out.display()
                        ),
                    };
                    slots.push(BatchSlot::ParentError(error_line(id, &error)));
                    continue;
                }
                accepted_output_paths.insert(canonical_key);
                allowed_outputs.push(raw_out.to_owned());
            }

            read_paths.extend(source_paths);
            slots.push(BatchSlot::Forwarded);
            spool
                .write_all(line.as_bytes())
                .and_then(|()| spool.write_all(b"\n"))
                .map_err(|source| DocsightError::Io {
                    path: PathBuf::from("<batch-stdin-spool>"),
                    source,
                })?;
            forwarded_count += 1;
        }
        spool.flush().map_err(|source| DocsightError::Io {
            path: PathBuf::from("<batch-stdin-spool>"),
            source,
        })?;
    }

    read_paths.sort();
    read_paths.dedup();
    allowed_outputs.sort();
    allowed_outputs.dedup();
    Ok(PreparedSandboxBatch {
        slots,
        forwarded_file,
        forwarded_count,
        read_paths,
        allowed_outputs,
    })
}

fn path_strings(paths: &[PathBuf]) -> Result<Vec<String>, DocsightError> {
    paths
        .iter()
        .map(|path| {
            path.to_str()
                .map(str::to_owned)
                .ok_or_else(|| DocsightError::InvalidArgument {
                    message: format!("sandbox path is not valid UTF-8: {}", path.display()),
                })
        })
        .collect()
}

pub(crate) fn run_sandboxed(cli: &crate::Cli) -> ExitCode {
    match execute_sandboxed(cli) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            let exit_code = error.exit_code();
            if crate::emit_error(&error, cli.structured_errors(), cli.agent_error_envelope())
                .is_err()
            {
                return ExitCode::from(40);
            }
            ExitCode::from(exit_code)
        }
    }
}

fn execute_sandboxed(cli: &crate::Cli) -> Result<u8, DocsightError> {
    let budget = cli.resource_budget()?;
    let policy = docsight_worker::SandboxPolicy::from_budget(&budget);
    let prepared = {
        let stdin = io::stdin();
        let mut reader = stdin.lock();
        prepare_sandbox_batch_streaming(&mut reader, None)?
    };
    if prepared.forwarded_count == 0 {
        let stdout = io::stdout();
        let mut writer = stdout.lock();
        for slot in &prepared.slots {
            if let BatchSlot::ParentError(value) = slot {
                serde_json::to_writer(&mut writer, value)
                    .map_err(crate::output_serialization_error)?;
                writer
                    .write_all(b"\n")
                    .and_then(|()| writer.flush())
                    .map_err(crate::stdout_error)?;
            }
        }
        return Ok(0);
    }
    let stage = if prepared.allowed_outputs.is_empty() {
        None
    } else {
        Some(
            tempfile::Builder::new()
                .prefix("docsight-batch-stage-")
                .tempdir()
                .map_err(|source| DocsightError::Io {
                    path: PathBuf::from("<batch-artifact-stage>"),
                    source,
                })?,
        )
    };
    let mut environment = vec![
        (
            docsight_worker::SANDBOX_CHILD_ENV.to_owned(),
            "1".to_owned(),
        ),
        (
            docsight_core::RESOURCE_BUDGET_ENV.to_owned(),
            serde_json::to_string(&budget).map_err(crate::output_serialization_error)?,
        ),
    ];
    let mut read_grants = path_strings(&prepared.read_paths)?;
    if let Some(stage_dir) = &stage {
        let stage_text = stage_dir
            .path()
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| DocsightError::InvalidArgument {
                message: format!(
                    "artifact staging path is not valid UTF-8: {}",
                    stage_dir.path().display()
                ),
            })?;
        read_grants.push(stage_text.clone());
        let stage_json = serde_json::to_string(std::slice::from_ref(&stage_text))
            .map_err(crate::output_serialization_error)?;
        environment.push((
            docsight_core::SANDBOX_ARTIFACT_STAGE_ENV.to_owned(),
            stage_text,
        ));
        environment.push((
            docsight_worker::SANDBOX_WRITE_PATHS_ENV.to_owned(),
            stage_json,
        ));
    }
    for credential in [
        &cli.password_file,
        &cli.password_before_file,
        &cli.password_after_file,
    ]
    .into_iter()
    .flatten()
    {
        if credential.is_file()
            && let Ok(canonical) = credential.canonicalize()
            && let Some(text) = canonical.to_str()
        {
            read_grants.push(text.to_owned());
        }
    }
    if !read_grants.is_empty() {
        environment.push((
            docsight_worker::SANDBOX_READ_PATHS_ENV.to_owned(),
            serde_json::to_string(&read_grants).map_err(crate::output_serialization_error)?,
        ));
    }
    crate::append_font_dir_read_grant(cli, &mut environment)?;
    let exe = std::env::current_exe().map_err(|source| DocsightError::Io {
        path: PathBuf::from("<current-executable>"),
        source,
    })?;
    let raw_args = crate::cache::strip_cache_arguments(
        std::env::args()
            .skip(1)
            .filter(|arg| arg != "--sandbox")
            .collect(),
    );
    let timeout = policy.wall_timeout_secs.map(Duration::from_secs);
    let max_output_bytes = policy.max_output_bytes;
    let mut session =
        docsight_worker::spawn_isolated_session(&exe, &policy, &raw_args, &environment)?;
    let (Some(mut child_stdin), Some(child_stdout), Some(mut child_stderr)) = (
        session.take_stdin(),
        session.take_stdout(),
        session.take_stderr(),
    ) else {
        let _ = session.terminate_and_cleanup();
        return Err(DocsightError::BackendFailure {
            backend: "batch-sandbox".to_owned(),
            message: "isolated batch pipes were not created".to_owned(),
        });
    };
    let mut forwarded_file = prepared.forwarded_file;
    let writer_handle = std::thread::Builder::new()
        .name("docsight-batch-stdin".to_owned())
        .spawn(move || {
            use std::io::Seek;
            if forwarded_file.seek(io::SeekFrom::Start(0)).is_ok() {
                let mut reader = io::BufReader::new(forwarded_file);
                let _ = io::copy(&mut reader, &mut child_stdin);
                let _ = child_stdin.flush();
            }
        })
        .map_err(|error| DocsightError::BackendFailure {
            backend: "batch-sandbox".to_owned(),
            message: format!("failed to start batch stdin writer: {error}"),
        })?;
    let slots = prepared.slots;
    let stdout_handle = std::thread::Builder::new()
        .name("docsight-batch-stdout".to_owned())
        .spawn(move || -> Result<usize, DocsightError> {
            let mut reader = io::BufReader::new(child_stdout);
            let stdout = io::stdout();
            let mut writer = stdout.lock();
            let mut total = 0_u64;
            let mut line = Vec::new();
            let mut received = 0_usize;
            for slot in slots {
                match slot {
                    BatchSlot::ParentError(value) => {
                        serde_json::to_writer(&mut writer, &value)
                            .map_err(crate::output_serialization_error)?;
                        writer
                            .write_all(b"\n")
                            .and_then(|()| writer.flush())
                            .map_err(crate::stdout_error)?;
                    }
                    BatchSlot::Forwarded => {
                        if !read_next_bounded_line(
                            &mut reader,
                            max_output_bytes,
                            &mut total,
                            &mut line,
                        )? {
                            break;
                        }
                        let trimmed = line.trim_ascii();
                        if trimmed.is_empty() {
                            continue;
                        }
                        writer
                            .write_all(trimmed)
                            .and_then(|()| writer.write_all(b"\n"))
                            .and_then(|()| writer.flush())
                            .map_err(crate::stdout_error)?;
                        received += 1;
                    }
                }
            }
            writer.flush().map_err(crate::stdout_error)?;
            Ok(received)
        })
        .map_err(|error| DocsightError::BackendFailure {
            backend: "batch-sandbox".to_owned(),
            message: format!("failed to start batch stdout reader: {error}"),
        })?;
    let stderr_handle = std::thread::Builder::new()
        .name("docsight-batch-stderr".to_owned())
        .spawn(move || {
            let mut err = io::stderr().lock();
            let result = io::copy(&mut child_stderr, &mut err).and_then(|_| err.flush());
            result.map_err(crate::stderr_error)
        })
        .map_err(|error| DocsightError::BackendFailure {
            backend: "batch-sandbox".to_owned(),
            message: format!("failed to start batch stderr reader: {error}"),
        })?;
    let code = session.wait_and_cleanup(timeout)?;
    writer_handle
        .join()
        .map_err(|_| DocsightError::BackendFailure {
            backend: "batch-sandbox".to_owned(),
            message: "batch stdin writer panicked".to_owned(),
        })?;
    let child_line_count = stdout_handle
        .join()
        .map_err(|_| DocsightError::BackendFailure {
            backend: "batch-sandbox".to_owned(),
            message: "batch stdout reader panicked".to_owned(),
        })??;
    stderr_handle
        .join()
        .map_err(|_| DocsightError::BackendFailure {
            backend: "batch-sandbox".to_owned(),
            message: "batch stderr reader panicked".to_owned(),
        })??;
    if code == 0
        && let Some(stage_dir) = &stage
    {
        docsight_core::publish_staged_artifacts(stage_dir.path(), &prepared.allowed_outputs)?;
    }
    if code == 0 && child_line_count != prepared.forwarded_count {
        return Err(DocsightError::BackendFailure {
            backend: "batch-sandbox".to_owned(),
            message: format!(
                "isolated batch returned {child_line_count} lines for {} forwarded operations",
                prepared.forwarded_count
            ),
        });
    }
    Ok(code)
}
