use docsight_core::{Diagnostic, DiagnosticSeverity, DocsightError, Document, Section};
use std::ops::Range;

const DEFAULT_PAGE_WIDTH_PT: f32 = 612.0;
const DEFAULT_PAGE_HEIGHT_PT: f32 = 792.0;
const DEFAULT_MARGIN_PT: f32 = 72.0;
const DEFAULT_HEADER_FOOTER_DISTANCE_PT: f32 = 36.0;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SectionGeometry {
    pub page_width: f32,
    pub page_height: f32,
    pub margin_top: f32,
    pub margin_bottom: f32,
    pub margin_left: f32,
    pub margin_right: f32,
    pub header_distance: f32,
    pub footer_distance: f32,
    pub columns: u32,
    pub column_gap: f32,
    pub column_widths: Option<Vec<f32>>,
    pub column_spacings: Option<Vec<f32>>,
}

impl SectionGeometry {
    pub fn from_section(section: &Section) -> Result<(Self, Vec<Diagnostic>), DocsightError> {
        let mut warnings = Vec::new();
        let normalize = |value: Option<f32>,
                         default: f32,
                         attribute: &str,
                         warnings: &mut Vec<Diagnostic>|
         -> f32 {
            let raw = value.unwrap_or(default);
            if raw < 0.0 {
                let normalized = raw.abs();
                warnings.push(Diagnostic {
                    code: "DOCX_SECTION_NEGATIVE_MARGIN_NORMALIZED".to_owned(),
                    severity: DiagnosticSeverity::Warning,
                    message: format!(
                        "section {} has negative {attribute} ({raw} pt); using {normalized} pt",
                        section.section_index
                    ),
                    effect: "the negative vertical margin or header/footer distance was normalized to its absolute value".to_owned(),
                    object: Some(section.id),
                    page: None,
                    occurrences: None,
                });
                normalized
            } else {
                raw
            }
        };
        let geometry = Self {
            page_width: section.page_width_pt.unwrap_or(DEFAULT_PAGE_WIDTH_PT),
            page_height: section.page_height_pt.unwrap_or(DEFAULT_PAGE_HEIGHT_PT),
            margin_top: normalize(
                section.margin_top_pt,
                DEFAULT_MARGIN_PT,
                "margin_top_pt",
                &mut warnings,
            ),
            margin_bottom: normalize(
                section.margin_bottom_pt,
                DEFAULT_MARGIN_PT,
                "margin_bottom_pt",
                &mut warnings,
            ),
            margin_left: section.margin_left_pt.unwrap_or(DEFAULT_MARGIN_PT) + section.gutter_pt,
            margin_right: section.margin_right_pt.unwrap_or(DEFAULT_MARGIN_PT),
            header_distance: normalize(
                section.header_distance_pt,
                DEFAULT_HEADER_FOOTER_DISTANCE_PT,
                "header_distance_pt",
                &mut warnings,
            ),
            footer_distance: normalize(
                section.footer_distance_pt,
                DEFAULT_HEADER_FOOTER_DISTANCE_PT,
                "footer_distance_pt",
                &mut warnings,
            ),
            columns: section.columns,
            column_gap: section.column_spacing_pt.unwrap_or(36.0),
            column_widths: section.column_widths_pt.clone(),
            column_spacings: section.column_spacings_pt.clone(),
        };
        let values = [
            geometry.page_width,
            geometry.page_height,
            geometry.margin_top,
            geometry.margin_bottom,
            geometry.margin_left,
            geometry.margin_right,
            geometry.header_distance,
            geometry.footer_distance,
        ];
        if values.iter().any(|value| !value.is_finite())
            || geometry.content_width() <= 0.0
            || geometry.content_height() <= 0.0
        {
            return Err(DocsightError::MalformedDocument {
                message: format!(
                    "DOCX section {} margins leave no positive page content area",
                    section.section_index
                ),
            });
        }
        Ok((geometry, warnings))
    }

    pub fn content_width(&self) -> f32 {
        self.column_width(0)
    }

    pub fn column_width(&self, column: u32) -> f32 {
        if let Some(widths) = &self.column_widths
            && let Some(width) = widths.get(column as usize)
            && width.is_finite()
            && *width > 0.0
        {
            return *width;
        }
        (self.full_content_width() - self.column_gap * self.columns.saturating_sub(1) as f32)
            / self.columns.max(1) as f32
    }

    pub fn column_offset_x(&self, column: u32) -> f32 {
        if let Some(widths) = &self.column_widths
            && (column as usize) < widths.len()
        {
            let mut offset = 0.0_f32;
            for index in 0..column as usize {
                let width = widths.get(index).copied().unwrap_or(0.0);
                let gap = self
                    .column_spacings
                    .as_ref()
                    .and_then(|gaps| gaps.get(index).copied())
                    .unwrap_or(self.column_gap);
                offset += width + gap;
            }
            return offset;
        }
        column as f32 * (self.content_width() + self.column_gap)
    }

    pub fn full_content_width(&self) -> f32 {
        self.page_width - self.margin_left - self.margin_right
    }

    pub fn content_bottom(&self) -> f32 {
        self.page_height - self.margin_bottom
    }

    pub fn content_height(&self) -> f32 {
        self.content_bottom() - self.margin_top
    }

    pub fn same_page_size(&self, other: &Self) -> bool {
        (self.page_width - other.page_width).abs() < 0.01
            && (self.page_height - other.page_height).abs() < 0.01
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SectionRange {
    pub section: usize,
    pub blocks: Range<usize>,
}

pub(crate) fn section_ranges(document: &Document) -> Result<Vec<SectionRange>, DocsightError> {
    Ok(document
        .section_block_ranges()?
        .into_iter()
        .enumerate()
        .map(|(section, blocks)| SectionRange { section, blocks })
        .collect())
}
