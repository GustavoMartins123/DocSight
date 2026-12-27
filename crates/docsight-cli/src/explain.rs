use docsight_core::{
    BlockContent, BlockContinuation, BlockKind, Diagnostic, DocsightError, Document,
    DocumentObject, OverlayKind, Rect, SourceSpan,
};
use docsight_render::{ObjectLayoutExplanation, PreparedDocument, explain_object_layout};
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct ExplainStyleProvenance {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub based_on: Option<String>,
    pub style_chain: Vec<String>,
    pub has_direct_format: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct TableMergeInfo {
    pub cell_id: String,
    pub row: u32,
    pub column: u32,
    pub row_span: u32,
    pub column_span: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ExplainTableInfo {
    pub rows: u32,
    pub columns: u32,
    pub header_rows: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detector: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column_widths_pt: Option<Vec<f32>>,
    pub merges: Vec<TableMergeInfo>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct RelatedLinkInfo {
    pub id: String,
    pub target: String,
    pub is_external: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct RelatedCommentInfo {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct RelatedNoteInfo {
    pub id: String,
    pub kind: &'static str,
    pub note_id: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ExplainResult {
    pub object_id: String,
    pub kind: &'static str,
    pub source: SourceSpan,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<Rect>,
    pub continuations: Vec<BlockContinuation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<ExplainStyleProvenance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table: Option<ExplainTableInfo>,
    pub related_links: Vec<RelatedLinkInfo>,
    pub related_comments: Vec<RelatedCommentInfo>,
    pub related_notes: Vec<RelatedNoteInfo>,
    pub confidence: f32,
    pub warnings: Vec<Diagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<ObjectLayoutExplanation>,
}

pub(crate) fn build_explain_result(
    prepared: &PreparedDocument<'_>,
    object_id: &str,
    include_layout: bool,
) -> Result<(ExplainResult, Vec<Diagnostic>), DocsightError> {
    let document = prepared.document()?;
    let Some(object) = document.resolve_object(object_id)? else {
        return Err(DocsightError::ObjectNotFound {
            object: object_id.to_owned(),
        });
    };
    let kind = object_kind_label(&object);
    let source = object.source().clone();
    let page = object.page();
    let bbox = object.bbox();
    let continuations = object.continuations().to_vec();
    let confidence = object.confidence();

    let (style, table) = match object {
        DocumentObject::Block { block, .. } => {
            let style = build_style_provenance(document, block);
            let table = match &block.content {
                BlockContent::Table(table_block) => Some(ExplainTableInfo {
                    rows: table_block.rows,
                    columns: table_block.columns,
                    header_rows: table_block.header_rows,
                    detector: table_block.detector.clone(),
                    column_widths_pt: table_block.column_widths_pt.clone(),
                    merges: table_block
                        .cells
                        .iter()
                        .filter(|cell| cell.row_span > 1 || cell.column_span > 1)
                        .map(|cell| TableMergeInfo {
                            cell_id: cell.id.as_str().to_owned(),
                            row: cell.row,
                            column: cell.column,
                            row_span: cell.row_span,
                            column_span: cell.column_span,
                        })
                        .collect(),
                }),
                _ => None,
            };
            (style, table)
        }
        DocumentObject::TableCell { table, .. } => (build_style_provenance(document, table), None),
        DocumentObject::Overlay(_) | DocumentObject::Hyperlink(_) => (None, None),
    };

    let source_path = source.path.as_str();
    let related_links = document
        .links
        .iter()
        .filter(|link| link.anchor_path.as_deref() == Some(source_path))
        .map(|link| RelatedLinkInfo {
            id: link.id.as_str().to_owned(),
            target: link.target.clone(),
            is_external: link.is_external,
        })
        .collect();
    let related_comments = document
        .comments
        .iter()
        .filter(|comment| comment.anchor_path.as_deref() == Some(source_path))
        .map(|comment| RelatedCommentInfo {
            id: comment.id.as_str().to_owned(),
            author: comment.author.clone(),
            text: comment.text.clone(),
        })
        .collect();
    let related_notes = document
        .blocks
        .iter()
        .filter_map(|block| match &block.content {
            BlockContent::Note(note) if note.anchor_path.as_deref() == Some(source_path) => {
                Some(RelatedNoteInfo {
                    id: block.id.as_str().to_owned(),
                    kind: match note.kind {
                        docsight_core::NoteKind::Footnote => "footnote",
                        docsight_core::NoteKind::Endnote => "endnote",
                    },
                    note_id: note.note_id.clone(),
                    text: note.text.clone(),
                })
            }
            _ => None,
        })
        .collect();

    let mut warnings: Vec<Diagnostic> = document
        .warnings
        .iter()
        .filter(|warning| warning.object.as_ref().map(|id| id.as_str()) == Some(object_id))
        .cloned()
        .collect();

    let layout = if include_layout {
        let explanation = explain_object_layout(prepared, object_id)?;
        let layout_warnings = match &explanation {
            ObjectLayoutExplanation::Docx(docx) => &docx.warnings,
            ObjectLayoutExplanation::Pdf(pdf) => &pdf.warnings,
        };
        for warning in layout_warnings {
            if !warnings.contains(warning) {
                warnings.push(warning.clone());
            }
        }
        Some(explanation)
    } else {
        None
    };

    let result = ExplainResult {
        object_id: object_id.to_owned(),
        kind,
        source,
        page,
        bbox,
        continuations,
        style,
        table,
        related_links,
        related_comments,
        related_notes,
        confidence,
        warnings: warnings.clone(),
        layout,
    };
    Ok((result, warnings))
}

fn object_kind_label(object: &DocumentObject<'_>) -> &'static str {
    match object {
        DocumentObject::Block { block, .. } => match block.kind {
            BlockKind::Paragraph => "paragraph",
            BlockKind::Heading => "heading",
            BlockKind::ListItem => "list_item",
            BlockKind::Table => "table",
            BlockKind::Figure => "figure",
            BlockKind::Shape => "shape",
            BlockKind::Note => "note",
            BlockKind::Unknown => "unknown",
        },
        DocumentObject::TableCell { .. } => "table_cell",
        DocumentObject::Overlay(overlay) => match overlay.kind {
            OverlayKind::Header => "header",
            OverlayKind::Footer => "footer",
            OverlayKind::Watermark => "watermark",
            OverlayKind::CommentMarker => "comment_marker",
            OverlayKind::Annotation => "annotation",
        },
        DocumentObject::Hyperlink(_) => "hyperlink",
    }
}

fn build_style_provenance(
    document: &Document,
    block: &docsight_core::Block,
) -> Option<ExplainStyleProvenance> {
    let style_id = match &block.content {
        BlockContent::Paragraph(p) => p.style_id.clone(),
        BlockContent::Heading(h) => h.style_id.clone(),
        BlockContent::ListItem(item) => item.style_id.clone(),
        _ => None,
    };
    if style_id.is_none() && block.format.is_default() {
        return None;
    }
    let mut style_chain = Vec::new();
    let mut seen = BTreeSet::new();
    let mut based_on = None;
    let mut cursor = style_id.as_deref();
    while let Some(id) = cursor {
        if !seen.insert(id.to_owned()) {
            break;
        }
        style_chain.push(id.to_owned());
        let Some(style) = document.styles.iter().find(|candidate| candidate.id == id) else {
            break;
        };
        if style_chain.len() == 1 {
            based_on = style.based_on.clone();
        }
        cursor = style.based_on.as_deref();
    }
    Some(ExplainStyleProvenance {
        style_id,
        based_on,
        style_chain,
        has_direct_format: !block.format.is_default(),
    })
}

pub(crate) fn format_explain_human(result: &ExplainResult) -> String {
    let mut out = String::new();
    out.push_str(&format!("Object: {}\n", result.object_id));
    out.push_str(&format!("Kind: {}\n", result.kind));
    out.push_str(&format!("Source: {}\n", result.source.path));
    if let Some(page) = result.page {
        out.push_str(&format!("Page: {page}\n"));
    }
    if let Some(bbox) = result.bbox {
        out.push_str(&format!(
            "BBox (pt): {:.2}, {:.2}, {:.2}, {:.2}\n",
            bbox.x0, bbox.y0, bbox.x1, bbox.y1
        ));
    }
    out.push_str(&format!("Confidence: {:.2}\n", result.confidence));
    if !result.continuations.is_empty() {
        let pages: Vec<String> = result
            .continuations
            .iter()
            .map(|c| c.page.to_string())
            .collect();
        out.push_str(&format!("Continuations: pages {}\n", pages.join(", ")));
    }
    if let Some(style) = &result.style {
        out.push_str(&format!(
            "Style: {} (chain: {}, direct_format: {})\n",
            style.style_id.as_deref().unwrap_or("<none>"),
            if style.style_chain.is_empty() {
                "<none>".to_owned()
            } else {
                style.style_chain.join(" -> ")
            },
            style.has_direct_format
        ));
    }
    if let Some(table) = &result.table {
        out.push_str(&format!(
            "Table grid: {}x{} (header_rows: {}, merges: {})\n",
            table.rows,
            table.columns,
            table.header_rows,
            table.merges.len()
        ));
    }
    if !result.related_links.is_empty() {
        out.push_str(&format!("Related links: {}\n", result.related_links.len()));
    }
    if !result.related_comments.is_empty() {
        out.push_str(&format!(
            "Related comments: {}\n",
            result.related_comments.len()
        ));
    }
    if !result.related_notes.is_empty() {
        out.push_str(&format!("Related notes: {}\n", result.related_notes.len()));
    }
    if let Some(layout) = &result.layout {
        match layout {
            ObjectLayoutExplanation::Docx(docx) => {
                out.push_str(&format!("Layout mode: {}\n", docx.layout_mode));
                let action_name = match docx.pagination_action {
                    docsight_layout::PaginationAction::PlacedInFlow => "placed_in_flow",
                    docsight_layout::PaginationAction::MovedToNextPage => "moved_to_next_page",
                    docsight_layout::PaginationAction::SplitAcrossPages => "split_across_pages",
                    docsight_layout::PaginationAction::ExplicitPageBreak => "explicit_page_break",
                    docsight_layout::PaginationAction::ColumnBreak => "column_break",
                    docsight_layout::PaginationAction::KeepChainMoved => "keep_chain_moved",
                    docsight_layout::PaginationAction::FootnoteReserved => "footnote_reserved",
                };
                out.push_str(&format!("Pagination action: {action_name}\n"));
                if let Some(remaining) = docx.remaining_height_before_pt {
                    out.push_str(&format!("Remaining height before (pt): {remaining:.2}\n"));
                }
                if let Some(width) = docx.available_line_width_pt {
                    out.push_str(&format!("Available line width (pt): {width:.2}\n"));
                }
                if let Some(lines) = &docx.line_breaks {
                    out.push_str(&format!("Line count: {}\n", lines.line_count));
                }
                if let Some(section) = &docx.section {
                    out.push_str(&format!(
                        "Section {}: {:.2}x{:.2} pt, columns={}, margins=[{:.2}, {:.2}, {:.2}, {:.2}]\n",
                        section.section_index,
                        section.page_width_pt,
                        section.page_height_pt,
                        section.columns,
                        section.margin_top_pt,
                        section.margin_right_pt,
                        section.margin_bottom_pt,
                        section.margin_left_pt
                    ));
                }
            }
            ObjectLayoutExplanation::Pdf(pdf) => {
                out.push_str(&format!("Layout mode: {}\n", pdf.layout_mode));
                if let Some(page) = &pdf.page {
                    out.push_str(&format!(
                        "PDF page {}: {:.2}x{:.2} pt, rotation={}, user_unit={}, streams={}, fonts={}\n",
                        page.page,
                        page.width_pt,
                        page.height_pt,
                        page.rotation,
                        page.user_unit,
                        page.content_stream_count,
                        page.font_resources.len()
                    ));
                }
            }
        }
    }
    if !result.warnings.is_empty() {
        out.push_str(&format!("Warnings: {}\n", result.warnings.len()));
        for warning in &result.warnings {
            out.push_str(&format!("  - {}: {}\n", warning.code, warning.message));
        }
    }
    out
}
