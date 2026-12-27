use docsight_core::{Block, BlockContent, DocsightError, Document, ResourceBudget};
use docsight_fonts::{
    DEFAULT_INSPECTED_FONTS, FontBook, FontFaceInfo, FontInventoryReport, FontResolutionEntry,
    FontResolutionRequest, FontResolutionStatus, FontSourceKind,
};
use serde::Serialize;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct FontDoctorRequest {
    pub family: String,
    pub bold: bool,
    pub italic: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt_name: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FontDoctorSource {
    Bundled,
    FontDir,
}

impl From<FontSourceKind> for FontDoctorSource {
    fn from(value: FontSourceKind) -> Self {
        match value {
            FontSourceKind::Bundled => Self::Bundled,
            FontSourceKind::FontDir => Self::FontDir,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FontDoctorStatus {
    Exact,
    Substitute,
    Unavailable,
}

impl From<FontResolutionStatus> for FontDoctorStatus {
    fn from(value: FontResolutionStatus) -> Self {
        match value {
            FontResolutionStatus::Exact => Self::Exact,
            FontResolutionStatus::Substitute => Self::Substitute,
            FontResolutionStatus::Unavailable => Self::Unavailable,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct FontDoctorFace {
    pub family: String,
    pub style: &'static str,
    pub bold: bool,
    pub italic: bool,
    pub source: FontDoctorSource,
    pub sha256: String,
    pub script_tags: Vec<&'static str>,
    pub covered_range_count: usize,
    pub covered_codepoint_count: u64,
}

impl From<FontFaceInfo> for FontDoctorFace {
    fn from(value: FontFaceInfo) -> Self {
        Self {
            family: value.family,
            style: value.style,
            bold: value.bold,
            italic: value.italic,
            source: value.source.into(),
            sha256: value.sha256,
            script_tags: value.script_tags,
            covered_range_count: value.covered_range_count,
            covered_codepoint_count: value.covered_codepoint_count,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct FontDoctorResolution {
    pub requested: String,
    pub bold: bool,
    pub italic: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_sha256: Option<String>,
    pub status: FontDoctorStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl From<FontResolutionEntry> for FontDoctorResolution {
    fn from(value: FontResolutionEntry) -> Self {
        Self {
            requested: value.requested,
            bold: value.bold,
            italic: value.italic,
            resolved: value.resolved,
            resolved_sha256: value.resolved_sha256,
            status: value.status.into(),
            reason: value.reason,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct FontDoctorReport {
    pub profile: &'static str,
    pub fingerprint: String,
    pub external_dir_configured: bool,
    pub external_file_count: usize,
    pub faces: Vec<FontDoctorFace>,
    pub resolutions: Vec<FontDoctorResolution>,
}

impl From<FontInventoryReport> for FontDoctorReport {
    fn from(value: FontInventoryReport) -> Self {
        Self {
            profile: value.profile,
            fingerprint: value.fingerprint,
            external_dir_configured: value.external_dir_configured,
            external_file_count: value.external_file_count,
            faces: value.faces.into_iter().map(Into::into).collect(),
            resolutions: value.resolutions.into_iter().map(Into::into).collect(),
        }
    }
}

pub fn default_font_requests() -> Vec<FontDoctorRequest> {
    DEFAULT_INSPECTED_FONTS
        .iter()
        .map(|family| FontDoctorRequest {
            family: (*family).to_owned(),
            bold: false,
            italic: false,
            alt_name: None,
        })
        .collect()
}

pub fn font_doctor_report(
    requests: &[FontDoctorRequest],
    budget: &ResourceBudget,
) -> Result<FontDoctorReport, DocsightError> {
    let book = FontBook::normalized_with_budget(budget)?;
    let font_requests: Vec<FontResolutionRequest> = requests
        .iter()
        .map(|req| FontResolutionRequest {
            family: req.family.clone(),
            bold: req.bold,
            italic: req.italic,
            alt_name: req.alt_name.clone(),
        })
        .collect();
    book.font_doctor_report(&font_requests).map(Into::into)
}

pub fn collect_document_font_requests(document: &Document) -> Vec<FontDoctorRequest> {
    let alt_for = |family: &str| -> Option<String> {
        document
            .font_table
            .iter()
            .find(|decl| decl.name.eq_ignore_ascii_case(family))
            .and_then(|decl| decl.alt_name.clone())
    };
    let mut requests = Vec::new();
    for decl in &document.font_table {
        if !decl.name.trim().is_empty() {
            requests.push(FontDoctorRequest {
                family: decl.name.clone(),
                bold: false,
                italic: false,
                alt_name: decl.alt_name.clone(),
            });
        }
    }
    for style in &document.styles {
        if let Some(family) = &style.font_family {
            requests.push(FontDoctorRequest {
                family: family.clone(),
                bold: style.bold.unwrap_or(false),
                italic: style.italic.unwrap_or(false),
                alt_name: alt_for(family),
            });
        }
    }
    for block in &document.blocks {
        collect_fonts_in_block(block, document, &alt_for, &mut requests);
    }
    for section in &document.sections {
        for hf in &section.headers_footers {
            for block in &hf.blocks {
                collect_fonts_in_block(block, document, &alt_for, &mut requests);
            }
        }
    }
    requests
}

fn collect_fonts_in_block(
    block: &Block,
    document: &Document,
    alt_for: &impl Fn(&str) -> Option<String>,
    requests: &mut Vec<FontDoctorRequest>,
) {
    let style_id = match &block.content {
        BlockContent::Paragraph(p) => p.style_id.as_deref(),
        BlockContent::Heading(h) => h.style_id.as_deref(),
        BlockContent::ListItem(item) => item.style_id.as_deref(),
        _ => None,
    };
    let style = style_id.and_then(|id| document.styles.iter().find(|s| s.id == id));
    let base_family = style
        .and_then(|s| s.font_family.as_deref())
        .unwrap_or(docsight_fonts::DEFAULT_FAMILY);
    let base_bold = style
        .and_then(|s| s.bold)
        .unwrap_or(matches!(block.content, BlockContent::Heading(_)));
    let base_italic = style.and_then(|s| s.italic).unwrap_or(false);
    if !block.inline_runs.is_empty() {
        for run in &block.inline_runs {
            let family = run.format.font_family.as_deref().unwrap_or(base_family);
            let bold = run.format.bold.unwrap_or(base_bold);
            let italic = run.format.italic.unwrap_or(base_italic);
            requests.push(FontDoctorRequest {
                family: family.to_owned(),
                bold,
                italic,
                alt_name: alt_for(family),
            });
            if let Some(ea_family) = &run.format.font_family_ea {
                requests.push(FontDoctorRequest {
                    family: ea_family.clone(),
                    bold,
                    italic,
                    alt_name: alt_for(ea_family),
                });
            }
            if let Some(cs_family) = &run.format.font_family_cs {
                requests.push(FontDoctorRequest {
                    family: cs_family.clone(),
                    bold: run.format.bold_cs.unwrap_or(bold),
                    italic: run.format.italic_cs.unwrap_or(italic),
                    alt_name: alt_for(cs_family),
                });
            }
        }
    } else if matches!(
        block.content,
        BlockContent::Paragraph(_)
            | BlockContent::Heading(_)
            | BlockContent::ListItem(_)
            | BlockContent::Note(_)
    ) {
        requests.push(FontDoctorRequest {
            family: base_family.to_owned(),
            bold: base_bold,
            italic: base_italic,
            alt_name: alt_for(base_family),
        });
    }
    if let BlockContent::ListItem(item) = &block.content
        && let Some(fmt) = &item.marker_format
    {
        let family = fmt.font_family.as_deref().unwrap_or(base_family);
        requests.push(FontDoctorRequest {
            family: family.to_owned(),
            bold: fmt.bold.unwrap_or(base_bold),
            italic: fmt.italic.unwrap_or(base_italic),
            alt_name: alt_for(family),
        });
    }
    if let BlockContent::Table(table) = &block.content {
        for cell in &table.cells {
            for child in &cell.blocks {
                collect_fonts_in_block(child, document, alt_for, requests);
            }
        }
    }
}
