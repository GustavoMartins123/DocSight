use crate::hash::{FxHashMap, FxHashSet};
use crate::{
    Block, BlockKind, Diagnostic, DocsightError, Document, DocumentFormat, DocumentObject,
    DocumentSource, ObjectId, OverlayKind, Rect,
};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

const TEXT_LOSS_CODES: &[&str] = &[
    "DOCX_RUN_ELEMENT_UNSUPPORTED",
    "DOCX_COMPLEX_FIELD_UNCLOSED",
];

const GLOBAL_TEXT_LOSS_CODES: &[&str] = &["PDF_TEXT_CODE_UNMAPPED"];

const RESOURCE_LOSS_CODES: &[&str] = &[
    "DOCX_IMAGE_RASTER_UNAVAILABLE",
    "DOCX_IMAGE_UNRESOLVED",
    "DOCX_EMBEDDED_OBJECT_INERT",
    "DOCX_ACTIVE_CONTENT_INERT",
];

const GEOMETRY_WARNING_CODES: &[&str] = &[
    "DOCX_BLOCK_TALLER_THAN_PAGE",
    "DOCX_FLOATING_WRAP_APPROXIMATED",
    "DOCX_FOOTNOTE_OVERFLOW",
    "DOCX_ROW_CONTENT_CLIPPED",
    "DOCX_WIDOW_CONTROL_RELAXED",
    "DOCX_SHAPE_VISUAL_OMITTED",
];

const GLOBAL_GEOMETRY_APPROXIMATION_CODES: &[&str] = &[
    "DOCX_SECTION_DEFAULTED",
    "DOCX_SECTION_GEOMETRY_DEFAULTED",
    "PDF_FONT_OUTLINE_MISSING",
];

const GLOBAL_VISUAL_UNSUPPORTED_CODES: &[&str] = &[
    "PDF_FONT_OUTLINE_MISSING",
    "PDF_EXTGSTATE_IGNORED",
    "PDF_CLIP_TEXT_VISUAL",
    "PDF_NEGATIVE_FONT_SIZE_VISUAL",
    "PDF_SOFT_MASK_IGNORED",
    "PDF_COLOR_SPACE_UNSUPPORTED",
    "PDF_PATTERN_PAINT_UNSUPPORTED",
    "PDF_BLEND_MODE_UNSUPPORTED",
    "PDF_NON_UNIFORM_STROKE_VISUAL",
    "PDF_SHADING_UNSUPPORTED",
    "DOCX_HEADER_FOOTER_UNRESOLVED",
    "DOCX_SHAPE_VISUAL_OMITTED",
];

const PAGE_APPROXIMATION_CODES: &[&str] = &["DOCX_LAYOUT_PAGINATED", "DOCX_FONT_NORMALIZED"];

const DOCX_RENDER_APPROXIMATION_CODES: &[&str] = &[
    "DOCX_FONT_NORMALIZED",
    "DOCX_FONT_ALT_NAME_USED",
    "DOCX_LAYOUT_PAGINATED",
    "DOCX_IMAGE_RASTER_UNAVAILABLE",
    "DOCX_BLOCK_TALLER_THAN_PAGE",
    "DOCX_FLOATING_WRAP_APPROXIMATED",
    "DOCX_FOOTNOTE_OVERFLOW",
    "DOCX_ROW_CONTENT_CLIPPED",
    "DOCX_SECTION_DEFAULTED",
    "DOCX_SECTION_GEOMETRY_DEFAULTED",
    "DOCX_HEADER_FOOTER_UNRESOLVED",
    "DOCX_SHAPE_VISUAL_OMITTED",
];

const DOCX_TEXT_APPROXIMATION_CODE: &str = "DOCX_RUN_ELEMENT_UNSUPPORTED";

const UNKNOWN_STRUCTURE_PENALTY: f32 = 1.000;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
    #[default]
    Exact,
    EvidenceLimited,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pagination {
    #[default]
    Native,
    Computed,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PageFidelity {
    pub pagination: Pagination,
    pub authoritative: bool,
    pub evidence_status: EvidenceStatus,
    pub reason_codes: Vec<String>,
}

fn warning_applies_to_page(
    document: &Document,
    warning: &Diagnostic,
    page_number: Option<u32>,
) -> bool {
    let Some(page_number) = page_number else {
        return true;
    };
    if let Some(page) = warning.page {
        return page == page_number;
    }
    if let Some(object) = &warning.object {
        return document
            .blocks
            .iter()
            .any(|block| &block.id == object && block.occupies_page(page_number));
    }
    true
}

pub fn page_fidelity(document: &Document, page_number: Option<u32>) -> PageFidelity {
    let codes: FxHashSet<&str> = document
        .warnings
        .iter()
        .filter(|warning| warning_applies_to_page(document, warning, page_number))
        .map(|warning| warning.code.as_str())
        .collect();
    let pagination = if codes
        .iter()
        .any(|code| PAGE_APPROXIMATION_CODES.contains(code))
    {
        Pagination::Computed
    } else {
        Pagination::Native
    };
    let mut reason_codes: Vec<String> = codes
        .into_iter()
        .filter(|code| {
            PAGE_APPROXIMATION_CODES.contains(code)
                || GLOBAL_GEOMETRY_APPROXIMATION_CODES.contains(code)
                || GEOMETRY_WARNING_CODES.contains(code)
        })
        .map(str::to_owned)
        .collect();
    reason_codes.sort_unstable();
    let authoritative = reason_codes.is_empty();
    PageFidelity {
        pagination,
        authoritative,
        evidence_status: if authoritative {
            EvidenceStatus::Exact
        } else {
            EvidenceStatus::EvidenceLimited
        },
        reason_codes,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FidelityProfile {
    pub text: f32,
    pub structure: f32,
    pub geometry: f32,
    pub visual: f32,
    pub reasons: Vec<String>,
}

impl FidelityProfile {
    pub fn overall(&self) -> f32 {
        (self.text + self.structure + self.geometry + self.visual) / 4.0
    }
}

pub struct FidelityInputs<'a> {
    pub blocks: &'a [&'a Block],
    pub glyph_coverage: f32,
    pub single_block_confidence: Option<f32>,
}

#[derive(Clone, Copy)]
enum WarningScope {
    Document,
    Page(u32),
    Object,
}

struct WarningIndex<'a> {
    warnings: Vec<&'a Diagnostic>,
    by_object: FxHashMap<ObjectId, SmallVec<[usize; 2]>>,
    by_page: FxHashMap<u32, SmallVec<[usize; 4]>>,
    objectless: Vec<usize>,
    text_loss_objects: FxHashSet<ObjectId>,
    geometry_warning_objects: FxHashSet<ObjectId>,
    resource_loss_objects: FxHashSet<ObjectId>,
    resource_reason_codes: Vec<&'a str>,
    resource_by_page: FxHashMap<u32, SmallVec<[&'a str; 2]>>,
    resource_by_object_no_page: FxHashMap<ObjectId, SmallVec<[&'a str; 2]>>,
    resource_global_no_page: SmallVec<[&'a str; 2]>,
}

impl<'a> WarningIndex<'a> {
    fn new(doc: &'a Document) -> Self {
        if doc.warnings.is_empty() {
            return Self {
                warnings: Vec::new(),
                by_object: FxHashMap::default(),
                by_page: FxHashMap::default(),
                objectless: Vec::new(),
                text_loss_objects: FxHashSet::default(),
                geometry_warning_objects: FxHashSet::default(),
                resource_loss_objects: FxHashSet::default(),
                resource_reason_codes: Vec::new(),
                resource_by_page: FxHashMap::default(),
                resource_by_object_no_page: FxHashMap::default(),
                resource_global_no_page: SmallVec::new(),
            };
        }
        let mut by_object: FxHashMap<ObjectId, SmallVec<[usize; 2]>> = FxHashMap::default();
        let mut by_page: FxHashMap<u32, SmallVec<[usize; 4]>> = FxHashMap::default();
        let mut objectless = Vec::new();
        let mut text_loss_objects = FxHashSet::default();
        let mut geometry_warning_objects = FxHashSet::default();
        let mut resource_loss_objects = FxHashSet::default();
        let mut resource_reason_codes = Vec::new();
        let mut resource_by_page: FxHashMap<u32, SmallVec<[&'a str; 2]>> = FxHashMap::default();
        let mut resource_by_object_no_page: FxHashMap<ObjectId, SmallVec<[&'a str; 2]>> =
            FxHashMap::default();
        let mut resource_global_no_page: SmallVec<[&'a str; 2]> = SmallVec::new();
        for (index, warning) in doc.warnings.iter().enumerate() {
            let code = warning.code.as_str();
            let is_resource = RESOURCE_LOSS_CODES.contains(&code);
            if let Some(object) = warning.object {
                by_object.entry(object).or_default().push(index);
                if TEXT_LOSS_CODES.contains(&code) {
                    text_loss_objects.insert(object);
                }
                if GEOMETRY_WARNING_CODES.contains(&code) {
                    geometry_warning_objects.insert(object);
                }
                if is_resource {
                    resource_loss_objects.insert(object);
                }
            } else {
                objectless.push(index);
            }
            if let Some(page) = warning.page {
                by_page.entry(page).or_default().push(index);
            }
            if is_resource {
                resource_reason_codes.push(code);
                match (warning.page, warning.object) {
                    (Some(page), _) => resource_by_page.entry(page).or_default().push(code),
                    (None, Some(object)) => {
                        resource_by_object_no_page
                            .entry(object)
                            .or_default()
                            .push(code);
                    }
                    (None, None) => resource_global_no_page.push(code),
                }
            }
        }
        resource_reason_codes.sort_unstable();
        resource_reason_codes.dedup();
        Self {
            warnings: doc.warnings.iter().collect(),
            by_object,
            by_page,
            objectless,
            text_loss_objects,
            geometry_warning_objects,
            resource_loss_objects,
            resource_reason_codes,
            resource_by_page,
            resource_by_object_no_page,
            resource_global_no_page,
        }
    }

    fn object_warnings(&self, object: ObjectId) -> impl Iterator<Item = &'a Diagnostic> + '_ {
        self.by_object
            .get(&object)
            .into_iter()
            .flatten()
            .copied()
            .map(|index| self.warnings[index])
    }

    #[cfg(test)]
    fn relevant(
        &self,
        block_ids: &FxHashSet<ObjectId>,
        section_ids: &FxHashSet<ObjectId>,
        pages: &[u32],
        scope: WarningScope,
    ) -> Vec<&'a Diagnostic> {
        if matches!(scope, WarningScope::Document) {
            return self.warnings.clone();
        }
        let mut indexes = FxHashSet::default();
        indexes.extend(self.objectless.iter().copied());
        for object in block_ids.iter().chain(section_ids.iter()) {
            if let Some(entries) = self.by_object.get(object) {
                indexes.extend(entries.iter().copied());
            }
        }
        for page in pages {
            if let Some(entries) = self.by_page.get(page) {
                indexes.extend(entries.iter().copied());
            }
        }
        let mut ordered: Vec<usize> = indexes.into_iter().collect();
        ordered.sort_unstable();
        ordered
            .into_iter()
            .filter(|index| {
                self.warnings[*index]
                    .page
                    .is_none_or(|page| pages.binary_search(&page).is_ok())
            })
            .filter_map(|index| self.warnings.get(index).copied())
            .collect()
    }

    fn relevant_reason_codes(
        &self,
        blocks: &[&Block],
        section_by_block: &FxHashMap<ObjectId, ObjectId>,
        scope: WarningScope,
    ) -> FxHashSet<&'a str> {
        let mut reasons = FxHashSet::default();
        if self.warnings.is_empty() {
            return reasons;
        }
        match scope {
            WarningScope::Document => {
                for warning in &self.warnings {
                    reasons.insert(warning.code.as_str());
                }
            }
            WarningScope::Page(page) => {
                for &index in &self.objectless {
                    let warning = self.warnings[index];
                    if warning.page.is_none_or(|p| p == page) {
                        reasons.insert(warning.code.as_str());
                    }
                }
                if !self.by_object.is_empty() {
                    let has_sections = !section_by_block.is_empty();
                    for block in blocks {
                        if let Some(entries) = self.by_object.get(&block.id) {
                            for &index in entries {
                                let warning = self.warnings[index];
                                if warning.page.is_none_or(|p| p == page) {
                                    reasons.insert(warning.code.as_str());
                                }
                            }
                        }
                        if has_sections
                            && let Some(section_id) = section_by_block.get(&block.id)
                            && let Some(entries) = self.by_object.get(section_id)
                        {
                            for &index in entries {
                                let warning = self.warnings[index];
                                if warning.page.is_none_or(|p| p == page) {
                                    reasons.insert(warning.code.as_str());
                                }
                            }
                        }
                    }
                }
                if let Some(entries) = self.by_page.get(&page) {
                    for &index in entries {
                        reasons.insert(self.warnings[index].code.as_str());
                    }
                }
            }
            WarningScope::Object => {
                let mut pages: SmallVec<[u32; 4]> = blocks
                    .iter()
                    .flat_map(|block| block.fragments().map(|(page, _)| page))
                    .collect();
                pages.sort_unstable();
                pages.dedup();
                for &index in &self.objectless {
                    let warning = self.warnings[index];
                    if warning
                        .page
                        .is_none_or(|page| pages.binary_search(&page).is_ok())
                    {
                        reasons.insert(warning.code.as_str());
                    }
                }
                if !self.by_object.is_empty() {
                    let has_sections = !section_by_block.is_empty();
                    for block in blocks {
                        if let Some(entries) = self.by_object.get(&block.id) {
                            for &index in entries {
                                let warning = self.warnings[index];
                                if warning
                                    .page
                                    .is_none_or(|page| pages.binary_search(&page).is_ok())
                                {
                                    reasons.insert(warning.code.as_str());
                                }
                            }
                        }
                        if has_sections
                            && let Some(section_id) = section_by_block.get(&block.id)
                            && let Some(entries) = self.by_object.get(section_id)
                        {
                            for &index in entries {
                                let warning = self.warnings[index];
                                if warning
                                    .page
                                    .is_none_or(|page| pages.binary_search(&page).is_ok())
                                {
                                    reasons.insert(warning.code.as_str());
                                }
                            }
                        }
                    }
                }
                for &page in &pages {
                    if let Some(entries) = self.by_page.get(&page) {
                        for &index in entries {
                            reasons.insert(self.warnings[index].code.as_str());
                        }
                    }
                }
            }
        }
        reasons
    }
}

struct FidelityContext<'a> {
    warnings: WarningIndex<'a>,
    section_by_block: FxHashMap<ObjectId, ObjectId>,
}

impl<'a> FidelityContext<'a> {
    fn new(doc: &'a Document) -> Self {
        let warnings = WarningIndex::new(doc);
        let mut section_by_block = FxHashMap::default();
        if !warnings.by_object.is_empty()
            && doc
                .sections
                .iter()
                .any(|section| warnings.by_object.contains_key(&section.id))
            && let Ok(ranges) = doc.section_block_ranges()
        {
            for (section, range) in doc.sections.iter().zip(ranges) {
                if !warnings.by_object.contains_key(&section.id) {
                    continue;
                }
                for block in &doc.blocks[range] {
                    section_by_block.insert(block.id, section.id);
                }
            }
        }
        Self {
            warnings,
            section_by_block,
        }
    }
}

fn measured_fidelity(doc: &Document, inputs: &FidelityInputs<'_>) -> FidelityProfile {
    let context = FidelityContext::new(doc);
    measured_fidelity_with_context(doc, inputs, &context, WarningScope::Object)
}

fn measured_fidelity_with_context(
    doc: &Document,
    inputs: &FidelityInputs<'_>,
    context: &FidelityContext<'_>,
    scope: WarningScope,
) -> FidelityProfile {
    let total = inputs.blocks.len();
    let has_warnings = !context.warnings.warnings.is_empty();
    let reasons = if has_warnings {
        context
            .warnings
            .relevant_reason_codes(inputs.blocks, &context.section_by_block, scope)
    } else {
        FxHashSet::default()
    };
    let has_text_loss_objects = !context.warnings.text_loss_objects.is_empty();
    let has_geometry_warning_objects = !context.warnings.geometry_warning_objects.is_empty();
    let has_object_warnings = !context.warnings.by_object.is_empty();

    let mut text_blocks_total = 0_usize;
    let mut text_blocks_affected = 0_usize;
    let mut unknown_blocks = 0_usize;
    let mut confidence_sum = 0.0_f32;
    let mut placed = 0_usize;
    let mut geometry_affected = 0_usize;
    let mut figures_total = 0_usize;
    let mut placeholder_figures = 0_usize;

    for block in inputs.blocks {
        match block.kind {
            BlockKind::Paragraph | BlockKind::Heading | BlockKind::ListItem | BlockKind::Note => {
                text_blocks_total += 1;
                if has_text_loss_objects && context.warnings.text_loss_objects.contains(&block.id) {
                    text_blocks_affected += 1;
                }
            }
            BlockKind::Unknown => {
                unknown_blocks += 1;
            }
            BlockKind::Figure => {
                figures_total += 1;
                if has_object_warnings
                    && context
                        .warnings
                        .object_warnings(block.id)
                        .any(|warning| warning.code == "DOCX_IMAGE_RASTER_UNAVAILABLE")
                {
                    placeholder_figures += 1;
                }
            }
            BlockKind::Table | BlockKind::Shape => {}
        }
        if doc.format == DocumentFormat::Pdf && inputs.single_block_confidence.is_none() {
            confidence_sum += block.confidence;
        }
        if block.page.is_some() && block.bbox.is_some() {
            placed += 1;
        }
        if has_geometry_warning_objects
            && context
                .warnings
                .geometry_warning_objects
                .contains(&block.id)
        {
            geometry_affected += 1;
        }
    }

    let text = if !reasons.is_empty()
        && GLOBAL_TEXT_LOSS_CODES
            .iter()
            .any(|code| reasons.contains(code))
    {
        0.0
    } else if text_blocks_total == 0 {
        1.0
    } else {
        1.0 - text_blocks_affected as f32 / text_blocks_total as f32
    };

    let structure = match doc.format {
        DocumentFormat::Docx => {
            if total == 0 {
                1.0
            } else {
                1.0 - UNKNOWN_STRUCTURE_PENALTY * unknown_blocks as f32 / total as f32
            }
        }
        DocumentFormat::Pdf => match inputs.single_block_confidence {
            Some(confidence) => confidence,
            None => {
                if total == 0 {
                    1.0
                } else {
                    confidence_sum / total as f32
                }
            }
        },
    };

    let placed_ratio = if total == 0 {
        1.0
    } else {
        placed as f32 / total as f32
    };
    let geometry_exact_ratio = if total == 0 {
        1.0
    } else {
        1.0 - geometry_affected as f32 / total as f32
    };
    let geometry = if !reasons.is_empty()
        && GLOBAL_GEOMETRY_APPROXIMATION_CODES
            .iter()
            .any(|code| reasons.contains(code))
    {
        0.0
    } else {
        placed_ratio * geometry_exact_ratio
    };

    let placeholder_share = if figures_total == 0 {
        0.0
    } else {
        placeholder_figures as f32 / figures_total as f32
    };
    let visual = if !reasons.is_empty()
        && GLOBAL_VISUAL_UNSUPPORTED_CODES
            .iter()
            .any(|code| reasons.contains(code))
    {
        0.0
    } else {
        inputs.glyph_coverage * (1.0 - placeholder_share)
    };

    let ordered_reasons = if reasons.is_empty() {
        Vec::new()
    } else {
        let mut codes: Vec<&str> = reasons.into_iter().collect();
        codes.sort_unstable();
        codes.into_iter().map(str::to_owned).collect()
    };
    FidelityProfile {
        text,
        structure,
        geometry,
        visual,
        reasons: ordered_reasons,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvidenceRecord {
    pub document_digest: String,
    pub object_id: ObjectId,
    pub kind: EvidenceKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_id: Option<ObjectId>,
    pub source_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<Rect>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub z_index: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reading_order: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    pub fidelity: FidelityProfile,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub render_fingerprint: Option<String>,
    pub text_fragment: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageStatus {
    Exact,
    Inferred,
    Approximated,
    Unsupported,
}

impl CoverageStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Inferred => "inferred",
            Self::Approximated => "approximated",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CoverageMetric {
    pub score: f32,
    pub status: CoverageStatus,
    pub reason_codes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CoverageRegion {
    pub page: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_id: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<Rect>,
    pub status: CoverageStatus,
    pub reason_code: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageCoverage {
    pub page: u32,
    pub text: CoverageMetric,
    pub structure: CoverageMetric,
    pub geometry: CoverageMetric,
    pub visual: CoverageMetric,
    pub resource: CoverageMetric,
    pub overall_fidelity: f32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<CoverageRegion>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CoverageReport {
    pub document_sha256: String,
    pub format: DocumentFormat,
    pub global: PageCoverage,
    pub pages: Vec<PageCoverage>,
    pub affected_objects_count: usize,
    pub unsupported_feature_count: usize,
    pub reason_codes: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Paragraph,
    Heading,
    ListItem,
    Table,
    Figure,
    Shape,
    Note,
    Unknown,
    TableCell,
    Header,
    Footer,
    Watermark,
    CommentMarker,
    Annotation,
    Hyperlink,
}

impl EvidenceKind {
    pub fn of(object: &DocumentObject<'_>) -> Self {
        match object {
            DocumentObject::Block { block, .. } => block.kind.into(),
            DocumentObject::TableCell { .. } => Self::TableCell,
            DocumentObject::Overlay(overlay) => overlay.kind.into(),
            DocumentObject::Hyperlink(_) => Self::Hyperlink,
        }
    }
}

impl From<BlockKind> for EvidenceKind {
    fn from(kind: BlockKind) -> Self {
        match kind {
            BlockKind::Paragraph => Self::Paragraph,
            BlockKind::Heading => Self::Heading,
            BlockKind::ListItem => Self::ListItem,
            BlockKind::Table => Self::Table,
            BlockKind::Figure => Self::Figure,
            BlockKind::Shape => Self::Shape,
            BlockKind::Note => Self::Note,
            BlockKind::Unknown => Self::Unknown,
        }
    }
}

impl From<OverlayKind> for EvidenceKind {
    fn from(kind: OverlayKind) -> Self {
        match kind {
            OverlayKind::Header => Self::Header,
            OverlayKind::Footer => Self::Footer,
            OverlayKind::Watermark => Self::Watermark,
            OverlayKind::CommentMarker => Self::CommentMarker,
            OverlayKind::Annotation => Self::Annotation,
        }
    }
}

pub fn compute_evidence(
    doc: &Document,
    source: &DocumentSource,
    object_id: &ObjectId,
    render_fingerprint: Option<String>,
    glyph_coverage: f32,
) -> Result<EvidenceRecord, DocsightError> {
    let object =
        doc.resolve_object(object_id.as_str())?
            .ok_or_else(|| DocsightError::ObjectNotFound {
                object: object_id.to_string(),
            })?;
    let anchor = object.anchor_block();
    let anchor_blocks: Vec<&Block> = anchor.into_iter().collect();

    let fidelity = measured_fidelity(
        doc,
        &FidelityInputs {
            blocks: &anchor_blocks,
            glyph_coverage,
            single_block_confidence: Some(object.confidence()),
        },
    );

    let full_text = object.text();
    let text_fragment = truncate_at_char_boundary(&full_text, 300);
    let source_span = object.source();
    let confidence = object.confidence();

    Ok(EvidenceRecord {
        document_digest: source.sha256().to_owned(),
        object_id: *object.id(),
        kind: EvidenceKind::of(&object),
        container_id: object.container().map(|container| container.id),
        source_path: source_span.path.clone(),
        source_offset: source_span.offset,
        page: object.page(),
        bbox: object.bbox(),
        z_index: anchor.map(|block| block.z_index),
        reading_order: object.reading_order(),
        confidence: if confidence < 0.999 {
            Some(confidence)
        } else {
            None
        },
        fidelity,
        render_fingerprint,
        text_fragment,
    })
}

fn truncate_at_char_boundary(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    format!("{}...", &text[..boundary])
}

fn global_region_kind(code: &str) -> (CoverageStatus, &'static str) {
    if GLOBAL_TEXT_LOSS_CODES.contains(&code) {
        (
            CoverageStatus::Approximated,
            "the page shows text codes the source encoding does not map to characters",
        )
    } else if GLOBAL_VISUAL_UNSUPPORTED_CODES.contains(&code) {
        (
            CoverageStatus::Unsupported,
            "the page is not backed by source-faithful geometry or rendering",
        )
    } else {
        (
            CoverageStatus::Approximated,
            "the page is not backed by source-faithful geometry or rendering",
        )
    }
}

fn metric_reason_codes(profile: &FidelityProfile, relevant: &[&str]) -> Vec<String> {
    profile
        .reasons
        .iter()
        .filter(|reason| relevant.contains(&reason.as_str()))
        .cloned()
        .collect()
}

fn coverage_metric(
    score: f32,
    exact_status: CoverageStatus,
    degraded_status: CoverageStatus,
    reasons: Vec<String>,
    unsupported: bool,
) -> CoverageMetric {
    let status = if unsupported {
        CoverageStatus::Unsupported
    } else if score >= 0.999 {
        exact_status
    } else {
        degraded_status
    };
    CoverageMetric {
        score,
        status,
        reason_codes: reasons,
    }
}

struct CoverageAccumulator<'a> {
    affected_ids: &'a mut FxHashSet<ObjectId>,
    reason_codes: &'a mut FxHashSet<String>,
}

struct PageCoverageInput<'doc, 'ctx> {
    doc: &'doc Document,
    context: &'ctx FidelityContext<'doc>,
    page: u32,
    page_blocks: &'ctx [&'doc Block],
    glyph_coverage: f32,
    include_regions: bool,
    is_global: bool,
}

fn page_coverage(
    input: PageCoverageInput<'_, '_>,
    accumulator: &mut CoverageAccumulator<'_>,
) -> PageCoverage {
    let PageCoverageInput {
        doc,
        context,
        page,
        page_blocks,
        glyph_coverage,
        include_regions,
        is_global,
    } = input;
    let affected_ids = &mut *accumulator.affected_ids;
    let all_reason_codes = &mut *accumulator.reason_codes;
    let fidelity = measured_fidelity_with_context(
        doc,
        &FidelityInputs {
            blocks: page_blocks,
            glyph_coverage,
            single_block_confidence: None,
        },
        context,
        if is_global {
            WarningScope::Document
        } else {
            WarningScope::Page(page)
        },
    );
    for reason in &fidelity.reasons {
        if !all_reason_codes.contains(reason.as_str()) {
            all_reason_codes.insert(reason.clone());
        }
    }

    let mut regions = Vec::new();

    if !fidelity.reasons.is_empty() {
        for code in GLOBAL_GEOMETRY_APPROXIMATION_CODES
            .iter()
            .chain(GLOBAL_VISUAL_UNSUPPORTED_CODES.iter())
            .chain(GLOBAL_TEXT_LOSS_CODES.iter())
        {
            if fidelity.reasons.iter().any(|reason| reason == code) {
                for block in page_blocks {
                    affected_ids.insert(block.id);
                }
                if include_regions
                    && !regions
                        .iter()
                        .any(|region: &CoverageRegion| region.reason_code == *code)
                {
                    let (status, description) = global_region_kind(code);
                    regions.push(CoverageRegion {
                        page,
                        object_id: None,
                        bbox: None,
                        status,
                        reason_code: (*code).to_owned(),
                        description: description.to_owned(),
                    });
                }
            }
        }
    }

    let has_object_warnings = !context.warnings.by_object.is_empty();
    let is_pdf = doc.format == DocumentFormat::Pdf;
    for block in page_blocks {
        if block.kind == BlockKind::Unknown {
            affected_ids.insert(block.id);
            if !all_reason_codes.contains("DOCX_BODY_ELEMENT_UNSUPPORTED") {
                all_reason_codes.insert("DOCX_BODY_ELEMENT_UNSUPPORTED".to_owned());
            }
            if include_regions {
                regions.push(CoverageRegion {
                    page,
                    object_id: Some(block.id),
                    bbox: region_bbox(block, page, is_global),
                    status: CoverageStatus::Unsupported,
                    reason_code: "DOCX_BODY_ELEMENT_UNSUPPORTED".to_owned(),
                    description:
                        "element preserved as an opaque node without semantic interpretation"
                            .to_owned(),
                });
            }
        }
        if has_object_warnings {
            if block.kind == BlockKind::Figure
                && context
                    .warnings
                    .object_warnings(block.id)
                    .any(|warning| warning.code == "DOCX_IMAGE_RASTER_UNAVAILABLE")
            {
                affected_ids.insert(block.id);
                if !all_reason_codes.contains("DOCX_IMAGE_RASTER_UNAVAILABLE") {
                    all_reason_codes.insert("DOCX_IMAGE_RASTER_UNAVAILABLE".to_owned());
                }
                if include_regions {
                    regions.push(CoverageRegion {
                        page,
                        object_id: Some(block.id),
                        bbox: region_bbox(block, page, is_global),
                        status: CoverageStatus::Unsupported,
                        reason_code: "DOCX_IMAGE_RASTER_UNAVAILABLE".to_owned(),
                        description: "embedded image bytes are not rasterized; visual evidence is a placeholder box"
                            .to_owned(),
                    });
                }
            }
            if context
                .warnings
                .object_warnings(block.id)
                .any(|warning| TEXT_LOSS_CODES.contains(&warning.code.as_str()))
            {
                affected_ids.insert(block.id);
                if include_regions {
                    regions.push(CoverageRegion {
                        page,
                        object_id: Some(block.id),
                        bbox: region_bbox(block, page, is_global),
                        status: CoverageStatus::Approximated,
                        reason_code: "DOCX_RUN_ELEMENT_UNSUPPORTED".to_owned(),
                        description:
                            "paragraph text may be incomplete because run content was not extracted"
                                .to_owned(),
                    });
                }
            }
            for warning in context
                .warnings
                .object_warnings(block.id)
                .filter(|warning| GEOMETRY_WARNING_CODES.contains(&warning.code.as_str()))
            {
                affected_ids.insert(block.id);
                if !all_reason_codes.contains(warning.code.as_str()) {
                    all_reason_codes.insert(warning.code.clone());
                }
                if include_regions {
                    regions.push(CoverageRegion {
                        page,
                        object_id: Some(block.id),
                        bbox: region_bbox(block, page, is_global),
                        status: CoverageStatus::Approximated,
                        reason_code: warning.code.clone(),
                        description: warning.effect.clone(),
                    });
                }
            }
        }
        if is_pdf && block.confidence < 0.95 {
            affected_ids.insert(block.id);
            let reason = if block.kind == BlockKind::Table {
                "INFERRED_TABLE"
            } else {
                "INFERRED_SEMANTICS"
            };
            if !all_reason_codes.contains(reason) {
                all_reason_codes.insert(reason.to_owned());
            }
            if include_regions {
                regions.push(CoverageRegion {
                    page,
                    object_id: Some(block.id),
                    bbox: region_bbox(block, page, is_global),
                    status: CoverageStatus::Inferred,
                    reason_code: reason.to_owned(),
                    description: format!(
                        "semantic structure inferred with confidence {:.3}",
                        block.confidence
                    ),
                });
            }
        }
    }

    let text_reasons = if fidelity.reasons.is_empty() {
        Vec::new()
    } else {
        metric_reason_codes(&fidelity, TEXT_LOSS_CODES)
    };
    let structure_unsupported = !page_blocks.is_empty()
        && page_blocks
            .iter()
            .all(|block| block.kind == BlockKind::Unknown);
    let geometry_reasons = if fidelity.reasons.is_empty() {
        Vec::new()
    } else {
        metric_reason_codes(
            &fidelity,
            &[
                "DOCX_BLOCK_TALLER_THAN_PAGE",
                "DOCX_WIDOW_CONTROL_RELAXED",
                "DOCX_SECTION_DEFAULTED",
                "DOCX_SECTION_GEOMETRY_DEFAULTED",
                "DOCX_SHAPE_VISUAL_OMITTED",
            ],
        )
    };
    let visual_reasons = if fidelity.reasons.is_empty() {
        Vec::new()
    } else {
        metric_reason_codes(
            &fidelity,
            &[
                "PDF_FONT_OUTLINE_MISSING",
                "DOCX_IMAGE_RASTER_UNAVAILABLE",
                "DOCX_HEADER_FOOTER_UNRESOLVED",
                "DOCX_SHAPE_VISUAL_OMITTED",
            ],
        )
    };
    let geometry_unsupported = !fidelity.reasons.is_empty()
        && GLOBAL_GEOMETRY_APPROXIMATION_CODES
            .iter()
            .any(|code| fidelity.reasons.iter().any(|reason| reason == code));
    let visual_unsupported = !fidelity.reasons.is_empty()
        && GLOBAL_VISUAL_UNSUPPORTED_CODES
            .iter()
            .any(|code| fidelity.reasons.iter().any(|reason| reason == code));

    PageCoverage {
        page,
        text: coverage_metric(
            fidelity.text,
            CoverageStatus::Exact,
            CoverageStatus::Approximated,
            text_reasons,
            false,
        ),
        structure: coverage_metric(
            fidelity.structure,
            CoverageStatus::Exact,
            CoverageStatus::Inferred,
            Vec::new(),
            structure_unsupported,
        ),
        geometry: coverage_metric(
            fidelity.geometry,
            CoverageStatus::Exact,
            CoverageStatus::Approximated,
            geometry_reasons,
            geometry_unsupported,
        ),
        visual: coverage_metric(
            fidelity.visual,
            CoverageStatus::Exact,
            CoverageStatus::Approximated,
            visual_reasons,
            visual_unsupported,
        ),
        resource: resource_coverage(doc, context, page, page_blocks, is_global),
        overall_fidelity: fidelity.overall(),
        regions,
    }
}

fn resource_coverage(
    doc: &Document,
    context: &FidelityContext<'_>,
    page: u32,
    page_blocks: &[&Block],
    is_global: bool,
) -> CoverageMetric {
    let lost_objects = &context.warnings.resource_loss_objects;
    let has_lost_objects = !lost_objects.is_empty();
    let mut total = 0usize;
    let mut lost = 0usize;

    for block in page_blocks {
        if block.kind == BlockKind::Figure {
            total += 1;
            if has_lost_objects && lost_objects.contains(&block.id) {
                lost += 1;
            }
        }
    }

    if is_global {
        for resource in &doc.resources {
            total += 1;
            if (has_lost_objects && lost_objects.contains(&resource.id))
                || resource.content_sha256.is_none()
            {
                lost += 1;
            }
        }
    }

    if total == 0 {
        return CoverageMetric {
            score: 1.0,
            status: CoverageStatus::Exact,
            reason_codes: Vec::new(),
        };
    }

    let reasons: Vec<String> = if context.warnings.resource_reason_codes.is_empty() {
        Vec::new()
    } else if is_global {
        context
            .warnings
            .resource_reason_codes
            .iter()
            .copied()
            .map(str::to_owned)
            .collect()
    } else {
        let mut codes: SmallVec<[&str; 4]> = SmallVec::new();
        if let Some(page_codes) = context.warnings.resource_by_page.get(&page) {
            codes.extend(page_codes.iter().copied());
        }
        if !context.warnings.resource_global_no_page.is_empty() {
            codes.extend(context.warnings.resource_global_no_page.iter().copied());
        }
        if !context.warnings.resource_by_object_no_page.is_empty() {
            for block in page_blocks {
                if let Some(obj_codes) = context.warnings.resource_by_object_no_page.get(&block.id)
                {
                    codes.extend(obj_codes.iter().copied());
                }
            }
        }
        codes.sort_unstable();
        codes.dedup();
        codes.into_iter().map(str::to_owned).collect()
    };

    let score = 1.0 - lost as f32 / total as f32;
    coverage_metric(
        score,
        CoverageStatus::Exact,
        CoverageStatus::Approximated,
        reasons,
        lost == total,
    )
}

fn unsupported_feature_count(doc: &Document) -> usize {
    doc.warnings
        .iter()
        .filter(|warning| {
            let code = warning.code.as_str();
            RESOURCE_LOSS_CODES.contains(&code)
                || GLOBAL_VISUAL_UNSUPPORTED_CODES.contains(&code)
                || GLOBAL_GEOMETRY_APPROXIMATION_CODES.contains(&code)
                || GLOBAL_TEXT_LOSS_CODES.contains(&code)
                || TEXT_LOSS_CODES.contains(&code)
                || GEOMETRY_WARNING_CODES.contains(&code)
                || code.contains("UNSUPPORTED")
                || code.contains("INERT")
                || code.contains("UNRESOLVED")
        })
        .count()
}

pub fn compute_coverage(
    doc: &Document,
    source: &DocumentSource,
    page_filter: Option<u32>,
    include_regions: bool,
    glyph_coverage: f32,
) -> Result<CoverageReport, DocsightError> {
    if page_filter == Some(0) {
        return Err(DocsightError::InvalidArgument {
            message: "page numbers are 1-based".to_owned(),
        });
    }
    if let Some(page) = page_filter
        && !doc.pages.iter().any(|candidate| candidate.number == page)
    {
        return Err(DocsightError::ObjectNotFound {
            object: format!("page {page}"),
        });
    }

    let mut affected_ids = FxHashSet::default();
    let mut all_reason_codes = FxHashSet::default();
    let context = FidelityContext::new(doc);

    let page_coverages = if let Some(page) = page_filter {
        let mut page_blocks: Vec<&Block> = Vec::new();
        for block in &doc.blocks {
            if block.occupies_page(page) {
                page_blocks.push(block);
            }
        }
        vec![page_coverage(
            PageCoverageInput {
                doc,
                context: &context,
                page,
                page_blocks: &page_blocks,
                glyph_coverage,
                include_regions,
                is_global: false,
            },
            &mut CoverageAccumulator {
                affected_ids: &mut affected_ids,
                reason_codes: &mut all_reason_codes,
            },
        )]
    } else {
        let page_count = doc.pages.len();
        let dense_pages = doc
            .pages
            .iter()
            .enumerate()
            .all(|(idx, p)| p.number as usize == idx + 1);
        let page_to_slot = if dense_pages {
            FxHashMap::default()
        } else {
            let mut map = FxHashMap::with_capacity_and_hasher(page_count, Default::default());
            for (idx, p) in doc.pages.iter().enumerate() {
                map.insert(p.number, idx);
            }
            map
        };
        let slot_of = |page: u32| -> Option<usize> {
            if dense_pages {
                let idx = page.checked_sub(1)? as usize;
                (idx < page_count).then_some(idx)
            } else {
                page_to_slot.get(&page).copied()
            }
        };

        let mut counts = vec![0_usize; page_count];
        let mut total_entries = 0_usize;
        for block in &doc.blocks {
            if block.continuations.is_empty() {
                if let Some(page) = block.page
                    && block.bbox.is_some()
                    && let Some(slot) = slot_of(page)
                {
                    counts[slot] += 1;
                    total_entries += 1;
                }
            } else {
                let mut occupied: SmallVec<[u32; 4]> = SmallVec::new();
                for (page, _) in block.fragments() {
                    if !occupied.contains(&page) {
                        occupied.push(page);
                        if let Some(slot) = slot_of(page) {
                            counts[slot] += 1;
                            total_entries += 1;
                        }
                    }
                }
            }
        }

        let mut offsets = Vec::with_capacity(page_count + 1);
        let mut running = 0_usize;
        offsets.push(0);
        for &count in &counts {
            running += count;
            offsets.push(running);
        }

        let flat_blocks: Vec<&Block> = if total_entries == 0 {
            Vec::new()
        } else {
            let mut buf = vec![&doc.blocks[0]; total_entries];
            let mut cursors = offsets[..page_count].to_vec();
            for block in &doc.blocks {
                if block.continuations.is_empty() {
                    if let Some(page) = block.page
                        && block.bbox.is_some()
                        && let Some(slot) = slot_of(page)
                    {
                        buf[cursors[slot]] = block;
                        cursors[slot] += 1;
                    }
                } else {
                    let mut occupied: SmallVec<[u32; 4]> = SmallVec::new();
                    for (page, _) in block.fragments() {
                        if !occupied.contains(&page) {
                            occupied.push(page);
                            if let Some(slot) = slot_of(page) {
                                buf[cursors[slot]] = block;
                                cursors[slot] += 1;
                            }
                        }
                    }
                }
            }
            buf
        };

        let mut coverages = Vec::with_capacity(page_count);
        for (slot, page_info) in doc.pages.iter().enumerate() {
            let page_blocks = &flat_blocks[offsets[slot]..offsets[slot + 1]];
            coverages.push(page_coverage(
                PageCoverageInput {
                    doc,
                    context: &context,
                    page: page_info.number,
                    page_blocks,
                    glyph_coverage,
                    include_regions,
                    is_global: false,
                },
                &mut CoverageAccumulator {
                    affected_ids: &mut affected_ids,
                    reason_codes: &mut all_reason_codes,
                },
            ));
        }
        coverages
    };

    let all_blocks: Vec<&Block> = doc.blocks.iter().collect();
    let global = page_coverage(
        PageCoverageInput {
            doc,
            context: &context,
            page: 0,
            page_blocks: &all_blocks,
            glyph_coverage,
            include_regions: false,
            is_global: true,
        },
        &mut CoverageAccumulator {
            affected_ids: &mut affected_ids,
            reason_codes: &mut all_reason_codes,
        },
    );

    let mut reason_codes: Vec<String> = all_reason_codes.into_iter().collect();
    reason_codes.sort_unstable();

    Ok(CoverageReport {
        document_sha256: source.sha256().to_owned(),
        format: source.format(),
        global,
        pages: page_coverages,
        affected_objects_count: affected_ids.len(),
        unsupported_feature_count: unsupported_feature_count(doc),
        reason_codes,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DocumentCapabilities {
    pub structure: CoverageStatus,
    pub text: CoverageStatus,
    pub render: CoverageStatus,
}

pub fn document_capabilities(document: &Document) -> DocumentCapabilities {
    let codes: FxHashSet<&str> = document
        .warnings
        .iter()
        .map(|warning| warning.code.as_str())
        .collect();
    match document.format {
        DocumentFormat::Docx => {
            DocumentCapabilities {
                structure: approximated_unless(codes.iter().any(|code| {
                    code.contains("UNSUPPORTED") && *code != DOCX_TEXT_APPROXIMATION_CODE
                })),
                text: approximated_unless(codes.contains(DOCX_TEXT_APPROXIMATION_CODE)),
                render: approximated_unless(
                    codes
                        .iter()
                        .any(|code| DOCX_RENDER_APPROXIMATION_CODES.contains(code)),
                ),
            }
        }
        DocumentFormat::Pdf => DocumentCapabilities {
            structure: CoverageStatus::Inferred,
            text: approximated_unless(
                codes
                    .iter()
                    .any(|code| GLOBAL_TEXT_LOSS_CODES.contains(code)),
            ),
            render: approximated_unless(
                codes
                    .iter()
                    .any(|code| GLOBAL_VISUAL_UNSUPPORTED_CODES.contains(code)),
            ),
        },
    }
}

fn approximated_unless(approximated: bool) -> CoverageStatus {
    if approximated {
        CoverageStatus::Approximated
    } else {
        CoverageStatus::Exact
    }
}

fn region_bbox(block: &Block, page: u32, is_global: bool) -> Option<Rect> {
    if is_global {
        block.bbox
    } else {
        block.bbox_on_page(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BlockContent, DocumentMetadata, FigureBlock, IrVersion, LayoutFlags, ParagraphFormat,
        SourceSpan, TrackedChanges,
    };

    #[test]
    fn page_fidelity_excludes_warnings_owned_by_other_pages() {
        let mut warning = Diagnostic::warning(
            "DOCX_WIDOW_CONTROL_RELAXED",
            "constraint relaxed on page 2".to_owned(),
            "page 2 geometry is approximate",
        );
        warning.page = Some(2);
        let document = Document {
            version: IrVersion::default(),
            id: "doc_test".to_owned(),
            sha256: "0".repeat(64),
            format: DocumentFormat::Docx,
            size_bytes: 1,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: Vec::new(),
            pages: Vec::new(),
            blocks: Vec::new(),
            resources: Vec::new(),
            links: Vec::new(),
            comments: Vec::new(),
            tracked_changes: TrackedChanges::default(),
            warnings: vec![warning],
            outlines: Vec::new(),
            page_labels: Vec::new(),
            structure_tree: Vec::new(),
            form_fields: Vec::new(),
            xmp_metadata: None,
            attachments: Vec::new(),
            bookmarks: Vec::new(),
            font_table: Vec::new(),
            custom_xml_parts: Vec::new(),
        };

        assert!(page_fidelity(&document, Some(1)).authoritative);
        assert!(!page_fidelity(&document, Some(2)).authoritative);
        assert!(!page_fidelity(&document, None).authoritative);
    }

    #[test]
    fn resource_reasons_and_indexed_warnings_stay_on_their_page() -> Result<(), DocsightError> {
        let figure = |page| -> Result<Block, DocsightError> {
            Ok(Block {
                id: ObjectId::from_raw(format!("figure_{page}"))?,
                kind: BlockKind::Figure,
                page: Some(page),
                bbox: Some(Rect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 10.0,
                    y1: 10.0,
                }),
                z_index: 0,
                reading_order: 0,
                source: SourceSpan::new(format!("figure_{page}")),
                confidence: 1.0,
                flags: LayoutFlags::default(),
                format: ParagraphFormat::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Figure(FigureBlock {
                    alt_text: None,
                    caption: None,
                    resource_id: None,
                    width_pt: None,
                    height_pt: None,
                    floating: None,
                }),
            })
        };
        let mut warning = Diagnostic::warning(
            "DOCX_IMAGE_RASTER_UNAVAILABLE",
            "page 2 image is not decoded".to_owned(),
            "page 2 visual evidence is incomplete",
        );
        warning.page = Some(2);
        warning.object = Some(ObjectId::from_raw("figure_2")?);
        let document = Document {
            version: IrVersion::default(),
            id: "doc_test".to_owned(),
            sha256: "0".repeat(64),
            format: DocumentFormat::Docx,
            size_bytes: 1,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: Vec::new(),
            pages: Vec::new(),
            blocks: vec![figure(1)?, figure(2)?],
            resources: Vec::new(),
            links: Vec::new(),
            comments: Vec::new(),
            tracked_changes: TrackedChanges::default(),
            warnings: vec![warning],
            outlines: Vec::new(),
            page_labels: Vec::new(),
            structure_tree: Vec::new(),
            form_fields: Vec::new(),
            xmp_metadata: None,
            attachments: Vec::new(),
            bookmarks: Vec::new(),
            font_table: Vec::new(),
            custom_xml_parts: Vec::new(),
        };
        let context = FidelityContext::new(&document);
        let page_one = resource_coverage(&document, &context, 1, &[&document.blocks[0]], false);
        let page_two = resource_coverage(&document, &context, 2, &[&document.blocks[1]], false);
        assert!(page_one.reason_codes.is_empty());
        assert_eq!(page_one.score, 1.0);
        assert_eq!(page_two.reason_codes, ["DOCX_IMAGE_RASTER_UNAVAILABLE"]);
        assert_eq!(page_two.score, 0.0);
        let ids = FxHashSet::from_iter([document.blocks[0].id]);
        let indexed =
            context
                .warnings
                .relevant(&ids, &FxHashSet::default(), &[1], WarningScope::Page(1));
        assert!(indexed.is_empty());
        let empty_blocks: [&Block; 0] = [];
        let inputs = FidelityInputs {
            blocks: &empty_blocks,
            glyph_coverage: 1.0,
            single_block_confidence: None,
        };
        let empty_page =
            measured_fidelity_with_context(&document, &inputs, &context, WarningScope::Page(1));
        assert!(empty_page.reasons.is_empty());
        let shared_inputs = FidelityInputs {
            blocks: &[&document.blocks[0], &document.blocks[1]],
            glyph_coverage: 1.0,
            single_block_confidence: None,
        };
        let scoped_page = measured_fidelity_with_context(
            &document,
            &shared_inputs,
            &context,
            WarningScope::Page(1),
        );
        assert!(scoped_page.reasons.is_empty());
        let global =
            measured_fidelity_with_context(&document, &inputs, &context, WarningScope::Document);
        assert_eq!(global.reasons, ["DOCX_IMAGE_RASTER_UNAVAILABLE"]);
        Ok(())
    }
}
