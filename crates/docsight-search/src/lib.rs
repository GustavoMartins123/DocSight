mod find;

pub use find::{
    FindMatch, FindMode, FindObjectKind, FindRequest, FindResult, FindSummary, MAX_FIND_MATCHES,
    MAX_FIND_REGEX_NEST_LIMIT, find, find_streaming, find_streaming_with_limit, find_summary,
    find_summary_with_index, find_summary_with_index_with_limit, find_summary_with_limit,
    find_summary_with_reader, find_summary_with_reader_with_limit, find_with_index,
    find_with_index_and_limit, find_with_index_streaming, find_with_index_streaming_with_limit,
    find_with_limit, find_with_reader, find_with_reader_and_limit, find_with_reader_streaming,
    find_with_reader_streaming_with_limit,
};

use docsight_core::{
    Block, BlockContent, BlockContinuation, BlockKind, Diagnostic, DocsightError, Document,
    DocumentFormat, DocumentObject, FxHashMap, ObjectId, Overlay, OverlayKind, Rect, SpatialEntry,
    SpatialEntryKind, SpatialSidecarIndex, SpatialSidecarReader,
};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

const RESOLVE_MATCHING: &str = "normalized_lexical";
const RESOLVE_THRESHOLD: f64 = 0.35;
const RESOLVE_AMBIGUITY_MARGIN: f64 = 0.03;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticKind {
    Paragraph,
    Heading,
    ListItem,
    Table,
    Figure,
    Shape,
    Note,
    Unknown,
    Header,
    Footer,
    Watermark,
    CommentMarker,
    Annotation,
    TableCell,
    Hyperlink,
}

impl From<BlockKind> for SemanticKind {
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

impl From<OverlayKind> for SemanticKind {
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticObject {
    pub id: ObjectId,
    pub kind: SemanticKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<Rect>,
    pub z_index: i32,
    pub reading_order: u32,
    pub source: String,
    pub confidence: f32,
    pub text_snippet: String,
    pub text_truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub continuations: Vec<BlockContinuation>,
}

impl SemanticObject {
    fn fragments(&self) -> Vec<(u32, Rect)> {
        self.page
            .zip(self.bbox)
            .into_iter()
            .chain(
                self.continuations
                    .iter()
                    .map(|continuation| (continuation.page, continuation.bbox)),
            )
            .collect()
    }

    fn geometry_on_page(&self, page: u32) -> Option<Rect> {
        self.fragments()
            .into_iter()
            .find(|(number, _)| *number == page)
            .map(|(_, bbox)| bbox)
    }
}

#[derive(Clone, Debug)]
struct Candidate {
    object: SemanticObject,
    search_text: String,
    heading_level: Option<u8>,
    style_id: Option<String>,
    alt_text: Option<String>,
    note_anchor_path: Option<String>,
}

impl Candidate {
    fn geometry(&self) -> Option<(u32, Rect)> {
        let page = self.object.page?;
        let bbox = self.object.bbox?;
        Rect::new(bbox.x0, bbox.y0, bbox.x1, bbox.y1)
            .ok()
            .map(|rect| (page, rect))
    }

    fn geometries(&self, pages: Option<PageRange>) -> Vec<(u32, Rect)> {
        self.object
            .fragments()
            .into_iter()
            .filter(|(page, _)| pages.is_none_or(|range| range.contains(*page)))
            .collect()
    }
}

struct LexicalProjection {
    normalized: String,
    tokens: BTreeSet<String>,
}

impl LexicalProjection {
    fn new(text: &str) -> Self {
        let normalized = normalize_lexical(text);
        let tokens = normalized.split_whitespace().map(str::to_owned).collect();
        Self { normalized, tokens }
    }
}

struct QueryLexicalProjection {
    normalized: String,
    tokens: BTreeSet<String>,
    casefolded: Vec<char>,
    normalized_chars: Vec<char>,
}

impl QueryLexicalProjection {
    fn new(text: &str) -> Self {
        let (casefolded, _) = casefold_chars(text);
        let (normalized_chars, _) = normalized_chars_with_map(text);
        let normalized = normalize_lexical(text);
        let tokens = normalized.split_whitespace().map(str::to_owned).collect();
        Self {
            normalized,
            tokens,
            casefolded,
            normalized_chars,
        }
    }
}

enum SpatialIndexSource<'a> {
    InMemory(&'a SpatialSidecarIndex),
    Reader(&'a SpatialSidecarReader),
}

impl SpatialIndexSource<'_> {
    fn page_bounds(&self, page: u32) -> Result<Option<Rect>, DocsightError> {
        match self {
            Self::InMemory(index) => Ok(index.page_bounds(page)),
            Self::Reader(reader) => reader.page_bounds(page),
        }
    }

    fn query_rect(&self, page: u32, rect: Rect) -> Result<Vec<SpatialEntry>, DocsightError> {
        match self {
            Self::InMemory(index) => {
                Ok(index.query_rect(page, rect).into_iter().copied().collect())
            }
            Self::Reader(reader) => reader.query_rect(page, rect),
        }
    }

    fn query_rect_inclusive(
        &self,
        page: u32,
        rect: Rect,
    ) -> Result<Vec<SpatialEntry>, DocsightError> {
        match self {
            Self::InMemory(index) => Ok(index
                .query_rect_inclusive(page, rect)
                .into_iter()
                .copied()
                .collect()),
            Self::Reader(reader) => reader.query_rect_inclusive(page, rect),
        }
    }

    fn nearest_where(
        &self,
        page: u32,
        rect: Rect,
        predicate: impl Fn(&SpatialEntry) -> bool,
    ) -> Result<Vec<SpatialEntry>, DocsightError> {
        match self {
            Self::InMemory(index) => Ok(index
                .nearest_where(page, rect, predicate)
                .into_iter()
                .copied()
                .collect()),
            Self::Reader(reader) => reader.nearest_where(page, rect, predicate),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SelectorKind {
    Object,
    Paragraph,
    Heading,
    ListItem,
    Table,
    Figure,
    Shape,
    Note,
    Unknown,
    Header,
    Footer,
    Watermark,
    CommentMarker,
    Annotation,
    Caption,
}

#[derive(Clone, Debug, PartialEq)]
enum SelectorFilter {
    HeadingLevelAtMost(u8),
    ConfidenceGreaterThan(f32),
    AltEquals(String),
    StyleEquals(String),
}

#[derive(Clone, Debug, PartialEq)]
struct Selector {
    kind: SelectorKind,
    filters: Vec<SelectorFilter>,
    contains: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SpatialOperator {
    Above,
    Below,
    Inside,
    Overlaps,
    Nearest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DistanceComparison {
    LessThan,
    LessThanOrEqual,
}

#[derive(Clone, Debug, PartialEq)]
enum QueryExpression {
    Select {
        pages: Option<PageRange>,
        selector: Selector,
    },
    Spatial {
        pages: Option<PageRange>,
        selector: Selector,
        operator: SpatialOperator,
        reference: Selector,
    },
    DistanceTo {
        pages: Option<PageRange>,
        selector: Selector,
        reference_id: String,
        comparison: DistanceComparison,
        distance_pt: f32,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PageRange {
    pub start: u32,
    pub end: u32,
}

impl PageRange {
    pub fn new(start: u32, end: u32) -> Result<Self, DocsightError> {
        if start == 0 || end == 0 || start > end {
            return Err(DocsightError::InvalidArgument {
                message: "page range must use 1-based inclusive pages with start not after end"
                    .to_owned(),
            });
        }
        Ok(Self { start, end })
    }

    pub fn contains(self, page: u32) -> bool {
        page >= self.start && page <= self.end
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryRelation {
    Above,
    Below,
    Inside,
    Overlaps,
    Nearest,
    DistanceTo,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpatialRelation {
    pub kind: QueryRelation,
    pub anchor: ObjectId,
    pub distance_pt: f64,
    pub matching_anchor_count: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueryMatch {
    pub object: SemanticObject,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relation: Option<SpatialRelation>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpatialQueryResult {
    pub query: String,
    pub total_matches: usize,
    pub geometry_unavailable_objects: usize,
    pub matches: Vec<QueryMatch>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpatialQueryExecution {
    pub result: SpatialQueryResult,
    pub warnings: Vec<Diagnostic>,
}

pub fn execute_spatial_query(
    document: &Document,
    query: &str,
) -> Result<SpatialQueryExecution, DocsightError> {
    execute_spatial_query_inner(document, query, None)
}

pub fn execute_spatial_query_with_index(
    document: &Document,
    query: &str,
    spatial_index: &SpatialSidecarIndex,
) -> Result<SpatialQueryExecution, DocsightError> {
    spatial_index.verify_document_sha256(&document.sha256)?;
    execute_spatial_query_inner(
        document,
        query,
        Some(SpatialIndexSource::InMemory(spatial_index)),
    )
}

pub fn execute_spatial_query_with_reader(
    document: &Document,
    query: &str,
    spatial_reader: &SpatialSidecarReader,
) -> Result<SpatialQueryExecution, DocsightError> {
    spatial_reader.verify_document_sha256(&document.sha256)?;
    spatial_reader.verify_checksum()?;
    execute_spatial_query_inner(
        document,
        query,
        Some(SpatialIndexSource::Reader(spatial_reader)),
    )
}

fn execute_spatial_query_inner(
    document: &Document,
    query: &str,
    spatial_index: Option<SpatialIndexSource<'_>>,
) -> Result<SpatialQueryExecution, DocsightError> {
    let expression = parse_query(query)?;
    if document.format == DocumentFormat::Pdf && expression_uses_caption(&expression) {
        return Err(DocsightError::UnsupportedFeature {
            feature: "DQL caption selector for PDF documents".to_owned(),
        });
    }
    let mut unavailable = BTreeSet::new();
    let mut matches = match expression {
        QueryExpression::Select { pages, selector } => {
            let selected = collect_selector_candidates(document, pages, &selector)?;
            selected
                .into_iter()
                .map(|candidate| QueryMatch {
                    object: candidate.object,
                    relation: None,
                })
                .collect()
        }
        QueryExpression::Spatial {
            pages,
            selector,
            operator,
            reference,
        } => {
            let selected = collect_selector_candidates(document, pages, &selector)?;
            let references = collect_selector_candidates(document, None, &reference)?;
            execute_relation_filtered(
                &selected,
                &references,
                pages,
                operator,
                spatial_index,
                &mut unavailable,
            )?
        }
        QueryExpression::DistanceTo {
            pages,
            selector,
            reference_id,
            comparison,
            distance_pt,
        } => {
            let reference = find_candidate_by_id(document, &reference_id)?.ok_or_else(|| {
                DocsightError::ObjectNotFound {
                    object: reference_id.clone(),
                }
            })?;
            let selected = collect_selector_candidates(document, pages, &selector)?;
            execute_distance_to_filtered(
                &selected,
                &reference,
                pages,
                comparison,
                distance_pt,
                &mut unavailable,
            )?
        }
    };
    matches.sort_by(query_match_cmp);
    let total_matches = matches.len();
    let geometry_unavailable_objects = unavailable.len();
    let warnings = if geometry_unavailable_objects == 0 {
        Vec::new()
    } else {
        vec![Diagnostic::warning(
            "SPATIAL_GEOMETRY_UNAVAILABLE",
            format!(
                "{geometry_unavailable_objects} selected object(s) had no canonical page geometry"
            ),
            "objects without page-point geometry were excluded from spatial relation evaluation",
        )]
    };
    Ok(SpatialQueryExecution {
        result: SpatialQueryResult {
            query: query.to_owned(),
            total_matches,
            geometry_unavailable_objects,
            matches,
        },
        warnings,
    })
}

fn expression_uses_caption(expression: &QueryExpression) -> bool {
    match expression {
        QueryExpression::Select { selector, .. } => selector.kind == SelectorKind::Caption,
        QueryExpression::Spatial {
            selector,
            reference,
            ..
        } => selector.kind == SelectorKind::Caption || reference.kind == SelectorKind::Caption,
        QueryExpression::DistanceTo { selector, .. } => selector.kind == SelectorKind::Caption,
    }
}

fn execute_relation_filtered(
    selected: &[Candidate],
    references: &[Candidate],
    pages: Option<PageRange>,
    operator: SpatialOperator,
    spatial_index: Option<SpatialIndexSource<'_>>,
    unavailable: &mut BTreeSet<String>,
) -> Result<Vec<QueryMatch>, DocsightError> {
    if spatial_index.is_none() {
        let _ = selected
            .len()
            .checked_mul(references.len())
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "DQL spatial comparisons".to_owned(),
                limit: usize::MAX as u64,
            })?;
    }
    let geometric_references = references
        .iter()
        .filter_map(|candidate| {
            let geometries = candidate.geometries(None);
            if geometries.is_empty() {
                unavailable.insert(candidate.object.id.to_string());
                return None;
            }
            Some((candidate, geometries))
        })
        .collect::<Vec<_>>();

    if let Some(spatial_index) = spatial_index {
        let mut ref_by_id: FxHashMap<ObjectId, usize> = FxHashMap::default();
        let mut refs_by_page: FxHashMap<u32, Vec<usize>> = FxHashMap::default();
        for (ref_idx, (reference, ref_geometries)) in geometric_references.iter().enumerate() {
            ref_by_id.insert(reference.object.id, ref_idx);
            let mut seen_pages = BTreeSet::new();
            for &(page, _) in ref_geometries {
                if seen_pages.insert(page) {
                    refs_by_page.entry(page).or_default().push(ref_idx);
                }
            }
        }
        let mut out = Vec::new();
        for candidate in selected {
            let geometries = candidate.geometries(pages);
            if geometries.is_empty() {
                unavailable.insert(candidate.object.id.to_string());
                continue;
            }
            let (matching_anchor_count, best) = if operator == SpatialOperator::Nearest {
                let mut shared_count = 0_usize;
                let mut seen_shared = BTreeSet::new();
                for &(page, _) in &geometries {
                    if let Some(page_refs) = refs_by_page.get(&page) {
                        for &ref_idx in page_refs {
                            if geometric_references[ref_idx].0.object.id != candidate.object.id
                                && seen_shared.insert(ref_idx)
                            {
                                shared_count += 1;
                            }
                        }
                    }
                }
                if shared_count == 0 {
                    continue;
                }
                let mut best: Option<(&Candidate, f64)> = None;
                for &(page, bbox) in &geometries {
                    let hits = spatial_index.nearest_where(page, bbox, |entry| {
                        entry.kind != SpatialEntryKind::Hyperlink
                            && entry.object_id != candidate.object.id
                            && ref_by_id.contains_key(&entry.object_id)
                    })?;
                    for hit in hits {
                        if let Some(&ref_idx) = ref_by_id.get(&hit.object_id) {
                            let reference = geometric_references[ref_idx].0;
                            let distance = rect_distance(bbox, hit.bbox);
                            let replace = match best {
                                None => true,
                                Some((prev_ref, prev_dist)) => distance
                                    .total_cmp(&prev_dist)
                                    .then_with(|| canonical_candidate_cmp(reference, prev_ref))
                                    .is_lt(),
                            };
                            if replace {
                                best = Some((reference, distance));
                            }
                        }
                    }
                }
                (shared_count, best)
            } else {
                let mut per_ref: BTreeMap<usize, f64> = BTreeMap::new();
                for &(page, bbox) in &geometries {
                    let query_rect = spatial_query_rect(&spatial_index, page, bbox, operator)?;
                    let hits = match query_rect {
                        Some(rect) if operator == SpatialOperator::Overlaps => {
                            spatial_index.query_rect(page, rect)?
                        }
                        Some(rect) => spatial_index.query_rect_inclusive(page, rect)?,
                        None => continue,
                    };
                    for hit in hits {
                        if hit.kind == SpatialEntryKind::Hyperlink
                            || hit.object_id == candidate.object.id
                        {
                            continue;
                        }
                        if let Some(&ref_idx) = ref_by_id.get(&hit.object_id)
                            && relation_matches(operator, bbox, hit.bbox)
                        {
                            let distance = rect_distance(bbox, hit.bbox);
                            per_ref
                                .entry(ref_idx)
                                .and_modify(|existing| {
                                    if distance < *existing {
                                        *existing = distance;
                                    }
                                })
                                .or_insert(distance);
                        }
                    }
                }
                let count = per_ref.len();
                let best = per_ref
                    .into_iter()
                    .map(|(ref_idx, distance)| (geometric_references[ref_idx].0, distance))
                    .min_by(|(left, left_d), (right, right_d)| {
                        left_d
                            .total_cmp(right_d)
                            .then_with(|| canonical_candidate_cmp(left, right))
                    });
                (count, best)
            };
            if let Some((reference, distance_pt)) = best {
                out.push(QueryMatch {
                    object: candidate.object.clone(),
                    relation: Some(SpatialRelation {
                        kind: relation_kind(operator),
                        anchor: reference.object.id,
                        distance_pt: round_points(distance_pt),
                        matching_anchor_count,
                    }),
                });
            }
        }
        return Ok(out);
    }

    Ok(selected
        .iter()
        .filter_map(|candidate| {
            let geometries = candidate.geometries(pages);
            if geometries.is_empty() {
                unavailable.insert(candidate.object.id.to_string());
                return None;
            }
            let mut applicable = geometric_references
                .iter()
                .filter_map(|(reference, reference_geometries)| {
                    if candidate.object.id == reference.object.id {
                        return None;
                    }
                    let distance = geometries
                        .iter()
                        .flat_map(|(page, bbox)| {
                            reference_geometries
                                .iter()
                                .filter(move |(reference_page, reference_bbox)| {
                                    page == reference_page
                                        && relation_matches(operator, *bbox, *reference_bbox)
                                })
                                .map(move |(_, reference_bbox)| {
                                    rect_distance(*bbox, *reference_bbox)
                                })
                        })
                        .min_by(f64::total_cmp)?;
                    Some((reference, distance))
                })
                .collect::<Vec<_>>();
            applicable.sort_by(|(left, left_distance), (right, right_distance)| {
                left_distance
                    .total_cmp(right_distance)
                    .then_with(|| canonical_candidate_cmp(left, right))
            });
            let matching_anchor_count = applicable.len();
            let (reference, distance_pt) = applicable.into_iter().next()?;
            Some(QueryMatch {
                object: candidate.object.clone(),
                relation: Some(SpatialRelation {
                    kind: relation_kind(operator),
                    anchor: reference.object.id,
                    distance_pt: round_points(distance_pt),
                    matching_anchor_count,
                }),
            })
        })
        .collect())
}

fn execute_distance_to_filtered(
    selected: &[Candidate],
    reference: &Candidate,
    pages: Option<PageRange>,
    comparison: DistanceComparison,
    limit_pt: f32,
    unavailable: &mut BTreeSet<String>,
) -> Result<Vec<QueryMatch>, DocsightError> {
    let reference_geometries = reference.geometries(None);
    if reference_geometries.is_empty() {
        return Err(DocsightError::UnsupportedFeature {
            feature: format!(
                "spatial query target {} has no canonical page-point geometry",
                reference.object.id
            ),
        });
    }

    Ok(selected
        .iter()
        .filter_map(|candidate| {
            if candidate.object.id == reference.object.id {
                return None;
            }
            let geometries = candidate.geometries(pages);
            if geometries.is_empty() {
                unavailable.insert(candidate.object.id.to_string());
                return None;
            }
            let distance_pt = geometries
                .iter()
                .flat_map(|(page, bbox)| {
                    reference_geometries
                        .iter()
                        .filter(move |(reference_page, _)| page == reference_page)
                        .map(move |(_, reference_bbox)| rect_distance(*bbox, *reference_bbox))
                })
                .min_by(f64::total_cmp)?;
            let matches = match comparison {
                DistanceComparison::LessThan => distance_pt < f64::from(limit_pt),
                DistanceComparison::LessThanOrEqual => distance_pt <= f64::from(limit_pt),
            };
            matches.then(|| QueryMatch {
                object: candidate.object.clone(),
                relation: Some(SpatialRelation {
                    kind: QueryRelation::DistanceTo,
                    anchor: reference.object.id,
                    distance_pt: round_points(distance_pt),
                    matching_anchor_count: 1,
                }),
            })
        })
        .collect())
}

fn spatial_query_rect(
    spatial_index: &SpatialIndexSource<'_>,
    page: u32,
    bbox: Rect,
    operator: SpatialOperator,
) -> Result<Option<Rect>, DocsightError> {
    let Some(bounds) = spatial_index.page_bounds(page)? else {
        return Ok(None);
    };
    let rect = match operator {
        SpatialOperator::Above => {
            let y1 = bounds.y1;
            if bbox.y1 <= y1 && bbox.x0 <= bbox.x1 {
                Some(Rect {
                    x0: bbox.x0,
                    y0: bbox.y1,
                    x1: bbox.x1,
                    y1,
                })
            } else {
                None
            }
        }
        SpatialOperator::Below => {
            let y0 = bounds.y0;
            if y0 <= bbox.y0 && bbox.x0 <= bbox.x1 {
                Some(Rect {
                    x0: bbox.x0,
                    y0,
                    x1: bbox.x1,
                    y1: bbox.y0,
                })
            } else {
                None
            }
        }
        SpatialOperator::Inside => {
            if bbox.x0 <= bbox.x1 && bbox.y0 <= bbox.y1 {
                Some(bbox)
            } else {
                None
            }
        }
        SpatialOperator::Overlaps => {
            if bbox.x0 < bbox.x1 && bbox.y0 < bbox.y1 {
                Some(bbox)
            } else {
                None
            }
        }
        SpatialOperator::Nearest => None,
    };
    Ok(rect)
}

fn relation_matches(operator: SpatialOperator, object: Rect, anchor: Rect) -> bool {
    match operator {
        SpatialOperator::Above => {
            object.y1 <= anchor.y0 && intervals_overlap(object.x0, object.x1, anchor.x0, anchor.x1)
        }
        SpatialOperator::Below => {
            object.y0 >= anchor.y1 && intervals_overlap(object.x0, object.x1, anchor.x0, anchor.x1)
        }
        SpatialOperator::Inside => {
            object.x0 >= anchor.x0
                && object.y0 >= anchor.y0
                && object.x1 <= anchor.x1
                && object.y1 <= anchor.y1
        }
        SpatialOperator::Overlaps => object.intersects(anchor),
        SpatialOperator::Nearest => true,
    }
}

fn relation_kind(operator: SpatialOperator) -> QueryRelation {
    match operator {
        SpatialOperator::Above => QueryRelation::Above,
        SpatialOperator::Below => QueryRelation::Below,
        SpatialOperator::Inside => QueryRelation::Inside,
        SpatialOperator::Overlaps => QueryRelation::Overlaps,
        SpatialOperator::Nearest => QueryRelation::Nearest,
    }
}

fn intervals_overlap(left_start: f32, left_end: f32, right_start: f32, right_end: f32) -> bool {
    left_start < right_end && right_start < left_end
}

fn rect_distance(left: Rect, right: Rect) -> f64 {
    let dx = if left.x1 < right.x0 {
        f64::from(right.x0 - left.x1)
    } else if right.x1 < left.x0 {
        f64::from(left.x0 - right.x1)
    } else {
        0.0
    };
    let dy = if left.y1 < right.y0 {
        f64::from(right.y0 - left.y1)
    } else if right.y1 < left.y0 {
        f64::from(left.y0 - right.y1)
    } else {
        0.0
    };
    dx.hypot(dy)
}

fn round_points(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn selector_parts_match(
    kind: SemanticKind,
    style_id: Option<&str>,
    heading_level: Option<u8>,
    alt_text: Option<&str>,
    search_text: &str,
    selector: &Selector,
) -> bool {
    let _ = search_text;
    let kind_ok = match selector.kind {
        SelectorKind::Object => true,
        SelectorKind::Paragraph => kind == SemanticKind::Paragraph,
        SelectorKind::Heading => kind == SemanticKind::Heading,
        SelectorKind::ListItem => kind == SemanticKind::ListItem,
        SelectorKind::Table => kind == SemanticKind::Table,
        SelectorKind::Figure => kind == SemanticKind::Figure,
        SelectorKind::Shape => kind == SemanticKind::Shape,
        SelectorKind::Note => kind == SemanticKind::Note,
        SelectorKind::Unknown => kind == SemanticKind::Unknown,
        SelectorKind::Header => kind == SemanticKind::Header,
        SelectorKind::Footer => kind == SemanticKind::Footer,
        SelectorKind::Watermark => kind == SemanticKind::Watermark,
        SelectorKind::CommentMarker => kind == SemanticKind::CommentMarker,
        SelectorKind::Annotation => kind == SemanticKind::Annotation,
        SelectorKind::Caption => {
            kind == SemanticKind::Paragraph
                && style_id.is_some_and(|style| style.eq_ignore_ascii_case("caption"))
        }
    };
    if !kind_ok {
        return false;
    }
    for filter in &selector.filters {
        let matched = match filter {
            SelectorFilter::HeadingLevelAtMost(level) => {
                heading_level.is_some_and(|value| value <= *level)
            }
            SelectorFilter::ConfidenceGreaterThan(_) => true,
            SelectorFilter::AltEquals(value) => alt_text == Some(value.as_str()),
            SelectorFilter::StyleEquals(value) => style_id == Some(value.as_str()),
        };
        if !matched {
            return false;
        }
    }
    true
}

fn selector_kind_matches(candidate: &Candidate, kind: SelectorKind) -> bool {
    selector_parts_match(
        candidate.object.kind,
        candidate.style_id.as_deref(),
        candidate.heading_level,
        candidate.alt_text.as_deref(),
        &candidate.search_text,
        &Selector {
            kind,
            filters: Vec::new(),
            contains: None,
        },
    )
}

fn block_occupies_range(block: &Block, pages: PageRange) -> bool {
    block.page.is_some_and(|page| pages.contains(page))
        || block
            .continuations
            .iter()
            .any(|continuation| pages.contains(continuation.page))
}

fn check_semantic_object_count(document: &Document) -> Result<usize, DocsightError> {
    let overlays = document.pages.iter().try_fold(0_usize, |total, page| {
        total
            .checked_add(page.overlays.len())
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "semantic viewport objects".to_owned(),
                limit: usize::MAX as u64,
            })
    })?;
    let object_count = document.blocks.len().checked_add(overlays).ok_or_else(|| {
        DocsightError::ResourceLimit {
            resource: "semantic viewport objects".to_owned(),
            limit: usize::MAX as u64,
        }
    })?;
    Ok(object_count)
}

fn block_meta(block: &Block) -> (Option<u8>, Option<&str>, Option<&str>, Option<&str>) {
    match &block.content {
        BlockContent::Paragraph(value) => (None, value.style_id.as_deref(), None, None),
        BlockContent::Heading(value) => (Some(value.level), value.style_id.as_deref(), None, None),
        BlockContent::ListItem(value) => (None, value.style_id.as_deref(), None, None),
        BlockContent::Table(_) => (None, None, None, None),
        BlockContent::Figure(value) => (None, None, value.alt_text.as_deref(), None),
        BlockContent::Shape(_) | BlockContent::Unknown(_) => (None, None, None, None),
        BlockContent::Note(value) => (None, None, None, value.anchor_path.as_deref()),
    }
}

fn block_matches_selector(block: &Block, selector: &Selector) -> bool {
    let (heading_level, style_id, alt_text, _) = block_meta(block);
    let kind: SemanticKind = block.kind.into();
    if !selector_parts_match(kind, style_id, heading_level, alt_text, "", selector) {
        return false;
    }
    if selector.filters.iter().any(|filter| match filter {
        SelectorFilter::ConfidenceGreaterThan(value) => block.confidence <= *value,
        _ => false,
    }) {
        return false;
    }
    if let Some(needle) = selector.contains.as_deref() {
        let mut found = false;
        block.visit_text(|chunk| {
            if chunk.contains(needle) {
                found = true;
            }
        });
        if !found && !block.text().contains(needle) {
            return false;
        }
    }
    true
}

fn overlay_matches_selector(overlay: &Overlay, selector: &Selector) -> bool {
    let kind: SemanticKind = overlay.kind.into();
    if !selector_parts_match(kind, None, None, None, "", selector) {
        return false;
    }
    if selector.filters.iter().any(|filter| match filter {
        SelectorFilter::ConfidenceGreaterThan(value) => 1.0 <= *value,
        _ => false,
    }) {
        return false;
    }
    selector
        .contains
        .as_deref()
        .is_none_or(|needle| overlay.text.contains(needle))
}

fn candidate_from_block(block: &Block) -> Candidate {
    let (heading_level, style_id, alt_text, note_anchor_path) = block_meta(block);
    let search_text = block.text();
    let (text_snippet, text_truncated) = semantic_snippet(&search_text);
    Candidate {
        object: SemanticObject {
            id: block.id,
            kind: block.kind.into(),
            page: block.page,
            bbox: block.bbox,
            z_index: block.z_index,
            reading_order: block.reading_order,
            source: block.source.path.clone(),
            confidence: block.confidence,
            text_snippet,
            text_truncated,
            continuations: block.continuations.clone(),
        },
        search_text,
        heading_level,
        style_id: style_id.map(str::to_owned),
        alt_text: alt_text.map(str::to_owned),
        note_anchor_path: note_anchor_path.map(str::to_owned),
    }
}

fn overlay_reading_order(
    document: &Document,
    page_number: u32,
    overlay_index: usize,
) -> Result<u32, DocsightError> {
    let page_max_order = document
        .blocks_on_page(page_number)
        .map(|block| block.reading_order)
        .max()
        .unwrap_or(0);
    let index = u32::try_from(overlay_index + 1).map_err(|_| DocsightError::ResourceLimit {
        resource: "page overlays".to_owned(),
        limit: u64::from(u32::MAX),
    })?;
    page_max_order
        .checked_add(index)
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "page overlay reading order".to_owned(),
            limit: u64::from(u32::MAX),
        })
}

fn candidate_from_overlay(overlay: &Overlay, reading_order: u32) -> Candidate {
    let (text_snippet, text_truncated) = semantic_snippet(&overlay.text);
    Candidate {
        object: SemanticObject {
            id: overlay.id,
            kind: overlay.kind.into(),
            page: Some(overlay.page),
            bbox: overlay.bbox,
            z_index: 1,
            reading_order,
            source: overlay.source.path.clone(),
            confidence: 1.0,
            text_snippet,
            text_truncated,
            continuations: Vec::new(),
        },
        search_text: overlay.text.clone(),
        heading_level: None,
        style_id: None,
        alt_text: None,
        note_anchor_path: None,
    }
}

fn collect_selector_candidates(
    document: &Document,
    pages: Option<PageRange>,
    selector: &Selector,
) -> Result<Vec<Candidate>, DocsightError> {
    let _ = check_semantic_object_count(document)?;
    let mut entries = Vec::new();
    for block in &document.blocks {
        if pages.is_some_and(|range| !block_occupies_range(block, range)) {
            continue;
        }
        if !block_matches_selector(block, selector) {
            continue;
        }
        entries.push(candidate_from_block(block));
    }
    for page in &document.pages {
        if pages.is_some_and(|range| !range.contains(page.number)) {
            continue;
        }
        let mut page_max_order: Option<u32> = None;
        for (index, overlay) in page.overlays.iter().enumerate() {
            if !overlay_matches_selector(overlay, selector) {
                continue;
            }
            let max_order = *page_max_order.get_or_insert_with(|| {
                document
                    .blocks_on_page(page.number)
                    .map(|block| block.reading_order)
                    .max()
                    .unwrap_or(0)
            });
            let idx = u32::try_from(index + 1).map_err(|_| DocsightError::ResourceLimit {
                resource: "page overlays".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
            let reading_order =
                max_order
                    .checked_add(idx)
                    .ok_or_else(|| DocsightError::ResourceLimit {
                        resource: "page overlay reading order".to_owned(),
                        limit: u64::from(u32::MAX),
                    })?;
            entries.push(candidate_from_overlay(overlay, reading_order));
        }
    }
    entries.sort_by(canonical_candidate_cmp);
    Ok(entries)
}

fn collect_matching_candidates(
    document: &Document,
    pages: Option<PageRange>,
    mut filter: impl FnMut(SemanticKind, Option<&str>, Option<u8>, Option<&str>, &str) -> bool,
) -> Result<Vec<Candidate>, DocsightError> {
    let _ = check_semantic_object_count(document)?;
    let _ = &mut filter;
    let mut entries = Vec::new();
    for block in &document.blocks {
        if pages.is_some_and(|range| !block_occupies_range(block, range)) {
            continue;
        }
        let (heading_level, style_id, alt_text, _) = block_meta(block);
        let kind: SemanticKind = block.kind.into();
        if !filter(kind, style_id, heading_level, alt_text, "") {
            continue;
        }
        entries.push(candidate_from_block(block));
    }
    for page in &document.pages {
        if pages.is_some_and(|range| !range.contains(page.number)) {
            continue;
        }
        let mut page_max_order: Option<u32> = None;
        for (index, overlay) in page.overlays.iter().enumerate() {
            let kind: SemanticKind = overlay.kind.into();
            if !filter(kind, None, None, None, &overlay.text) {
                continue;
            }
            let max_order = *page_max_order.get_or_insert_with(|| {
                document
                    .blocks_on_page(page.number)
                    .map(|block| block.reading_order)
                    .max()
                    .unwrap_or(0)
            });
            let idx = u32::try_from(index + 1).map_err(|_| DocsightError::ResourceLimit {
                resource: "page overlays".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
            let reading_order =
                max_order
                    .checked_add(idx)
                    .ok_or_else(|| DocsightError::ResourceLimit {
                        resource: "page overlay reading order".to_owned(),
                        limit: u64::from(u32::MAX),
                    })?;
            entries.push(candidate_from_overlay(overlay, reading_order));
        }
    }
    entries.sort_by(canonical_candidate_cmp);
    Ok(entries)
}

fn find_candidate_by_id(
    document: &Document,
    object_id: &str,
) -> Result<Option<Candidate>, DocsightError> {
    if let Some(block) = document.blocks.iter().find(|b| b.id.as_str() == object_id) {
        return Ok(Some(candidate_from_block(block)));
    }
    for page in &document.pages {
        if let Some((index, overlay)) = page
            .overlays
            .iter()
            .enumerate()
            .find(|(_, overlay)| overlay.id.as_str() == object_id)
        {
            let order = overlay_reading_order(document, page.number, index)?;
            return Ok(Some(candidate_from_overlay(overlay, order)));
        }
    }
    Ok(None)
}

fn candidates_on_pages(
    document: &Document,
    pages: PageRange,
) -> Result<Vec<Candidate>, DocsightError> {
    collect_matching_candidates(document, Some(pages), |_, _, _, _, _| true)
}

fn semantic_snippet(text: &str) -> (String, bool) {
    const MAX_CHARS: usize = 240;
    if text.chars().count() <= MAX_CHARS {
        return (text.to_owned(), false);
    }
    (text.chars().take(MAX_CHARS).collect(), true)
}

fn canonical_candidate_cmp(left: &Candidate, right: &Candidate) -> Ordering {
    left.object
        .page
        .unwrap_or(u32::MAX)
        .cmp(&right.object.page.unwrap_or(u32::MAX))
        .then_with(|| left.object.reading_order.cmp(&right.object.reading_order))
        .then_with(|| left.object.id.cmp(&right.object.id))
}

fn query_match_cmp(left: &QueryMatch, right: &QueryMatch) -> Ordering {
    left.object
        .page
        .unwrap_or(u32::MAX)
        .cmp(&right.object.page.unwrap_or(u32::MAX))
        .then_with(|| left.object.reading_order.cmp(&right.object.reading_order))
        .then_with(|| left.object.id.cmp(&right.object.id))
}

fn parse_query(input: &str) -> Result<QueryExpression, DocsightError> {
    let input = input.trim();
    if input.is_empty() {
        return invalid_query("query must not be empty");
    }
    let (pages, input) = parse_page_scope(input)?;
    let (selector, rest) = parse_selector(input)?;
    let rest = rest.trim_start();
    if rest.is_empty() {
        return Ok(QueryExpression::Select { pages, selector });
    }
    if let Some(rest) = rest.strip_prefix("distance-to(") {
        let (reference_id, rest) = parse_until_close_paren(rest)?;
        validate_object_id(reference_id)?;
        let rest = rest.trim_start();
        let (comparison, rest) = if let Some(rest) = rest.strip_prefix("<=") {
            (DistanceComparison::LessThanOrEqual, rest)
        } else if let Some(rest) = rest.strip_prefix('<') {
            (DistanceComparison::LessThan, rest)
        } else {
            return invalid_query("distance-to requires '<' or '<=' followed by a point distance");
        };
        let distance_pt = parse_points(rest.trim_start())?;
        return Ok(QueryExpression::DistanceTo {
            pages,
            selector,
            reference_id: reference_id.to_owned(),
            comparison,
            distance_pt,
        });
    }
    let (operator, rest) = parse_operator(rest)?;
    let (reference_input, rest) = parse_until_close_paren(rest)?;
    if !rest.trim().is_empty() {
        return invalid_query("unexpected input after spatial relation");
    }
    let (reference, remaining) = parse_selector(reference_input)?;
    if !remaining.trim().is_empty() {
        return invalid_query("spatial relation reference must contain one selector");
    }
    Ok(QueryExpression::Spatial {
        pages,
        selector,
        operator,
        reference,
    })
}

fn parse_page_scope(input: &str) -> Result<(Option<PageRange>, &str), DocsightError> {
    let Some(rest) = input.strip_prefix("page[") else {
        return Ok((None, input));
    };
    let (value, rest) = parse_until_close_bracket(rest)?;
    if !rest.starts_with(char::is_whitespace) {
        return invalid_query("page scope must be followed by a selector");
    }
    let (start, end) = match value.split_once("..") {
        Some((start, end)) => (start, end),
        None => (value, value),
    };
    let start = start
        .parse::<u32>()
        .map_err(|_| DocsightError::InvalidArgument {
            message: "DQL page scope has an invalid start page".to_owned(),
        })?;
    let end = end
        .parse::<u32>()
        .map_err(|_| DocsightError::InvalidArgument {
            message: "DQL page scope has an invalid end page".to_owned(),
        })?;
    Ok((Some(PageRange::new(start, end)?), rest.trim_start()))
}

fn parse_selector(input: &str) -> Result<(Selector, &str), DocsightError> {
    let input = input.trim_start();
    let identifier_len = input
        .char_indices()
        .take_while(|(_, character)| character.is_ascii_lowercase() || *character == '_')
        .map(|(index, character)| index + character.len_utf8())
        .last()
        .unwrap_or(0);
    if identifier_len == 0 {
        return invalid_query("selector must start with a lowercase object kind");
    }
    let kind = parse_selector_kind(&input[..identifier_len])?;
    let mut rest = &input[identifier_len..];
    let mut filters = Vec::new();
    while let Some(bracketed) = rest.strip_prefix('[') {
        let (filter, next) = parse_until_close_bracket(bracketed)?;
        filters.push(parse_filter(kind, filter)?);
        rest = next;
    }
    let rest_after_space = rest.trim_start();
    let contains = if let Some(contains_input) = rest_after_space.strip_prefix("contains(") {
        let (argument, next) = parse_until_close_paren(contains_input)?;
        let text = serde_json::from_str::<String>(argument).map_err(|_| {
            DocsightError::InvalidArgument {
                message: "contains requires a JSON string literal".to_owned(),
            }
        })?;
        rest = next;
        Some(text)
    } else {
        None
    };
    Ok((
        Selector {
            kind,
            filters,
            contains,
        },
        rest,
    ))
}

fn parse_selector_kind(input: &str) -> Result<SelectorKind, DocsightError> {
    match input {
        "object" => Ok(SelectorKind::Object),
        "paragraph" => Ok(SelectorKind::Paragraph),
        "heading" => Ok(SelectorKind::Heading),
        "list_item" => Ok(SelectorKind::ListItem),
        "table" => Ok(SelectorKind::Table),
        "figure" => Ok(SelectorKind::Figure),
        "shape" => Ok(SelectorKind::Shape),
        "note" => Ok(SelectorKind::Note),
        "unknown" => Ok(SelectorKind::Unknown),
        "header" => Ok(SelectorKind::Header),
        "footer" => Ok(SelectorKind::Footer),
        "watermark" => Ok(SelectorKind::Watermark),
        "comment_marker" => Ok(SelectorKind::CommentMarker),
        "annotation" => Ok(SelectorKind::Annotation),
        "caption" => Ok(SelectorKind::Caption),
        _ => Err(DocsightError::UnsupportedFeature {
            feature: format!("DQL selector '{input}'"),
        }),
    }
}

fn parse_filter(kind: SelectorKind, input: &str) -> Result<SelectorFilter, DocsightError> {
    if let Some(value) = input.strip_prefix("level<=") {
        if kind != SelectorKind::Heading {
            return invalid_query("level filter is valid only for heading selectors");
        }
        let value = value
            .parse::<u8>()
            .map_err(|_| DocsightError::InvalidArgument {
                message: "heading level filter must contain an integer".to_owned(),
            })?;
        if value == 0 {
            return invalid_query("heading level filter must be at least 1");
        }
        return Ok(SelectorFilter::HeadingLevelAtMost(value));
    }
    if let Some(value) = input.strip_prefix("confidence>") {
        let value = value
            .parse::<f32>()
            .map_err(|_| DocsightError::InvalidArgument {
                message: "confidence filter must contain a finite number".to_owned(),
            })?;
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return invalid_query("confidence filter must be between 0 and 1");
        }
        return Ok(SelectorFilter::ConfidenceGreaterThan(value));
    }
    if let Some(value) = input.strip_prefix("alt=") {
        if kind != SelectorKind::Figure {
            return invalid_query("alt filter is valid only for figure selectors");
        }
        let value = parse_json_string(value, "alt filter")?;
        return Ok(SelectorFilter::AltEquals(value));
    }
    if let Some(value) = input.strip_prefix("style=") {
        if !matches!(
            kind,
            SelectorKind::Paragraph | SelectorKind::Heading | SelectorKind::ListItem
        ) {
            return invalid_query("style filter is valid only for text block selectors");
        }
        let value = parse_json_string(value, "style filter")?;
        return Ok(SelectorFilter::StyleEquals(value));
    }
    invalid_query("unsupported selector filter")
}

fn parse_json_string(input: &str, label: &str) -> Result<String, DocsightError> {
    serde_json::from_str(input).map_err(|_| DocsightError::InvalidArgument {
        message: format!("{label} requires a JSON string literal"),
    })
}

fn parse_operator(input: &str) -> Result<(SpatialOperator, &str), DocsightError> {
    for (name, operator) in [
        ("above(", SpatialOperator::Above),
        ("below(", SpatialOperator::Below),
        ("inside(", SpatialOperator::Inside),
        ("overlaps(", SpatialOperator::Overlaps),
        ("nearest(", SpatialOperator::Nearest),
    ] {
        if let Some(rest) = input.strip_prefix(name) {
            return Ok((operator, rest));
        }
    }
    invalid_query("expected one of above, below, inside, overlaps, nearest, or distance-to")
}

fn parse_until_close_bracket(input: &str) -> Result<(&str, &str), DocsightError> {
    let Some(index) = input.find(']') else {
        return invalid_query("selector filter is missing a closing ']'");
    };
    Ok((&input[..index], &input[index + 1..]))
}

fn parse_until_close_paren(input: &str) -> Result<(&str, &str), DocsightError> {
    let mut quote = false;
    let mut escaped = false;
    let mut depth = 0_u32;
    for (index, character) in input.char_indices() {
        if quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                quote = false;
            }
        } else if character == '"' {
            quote = true;
        } else if character == '(' {
            depth = depth
                .checked_add(1)
                .ok_or_else(|| DocsightError::ResourceLimit {
                    resource: "DQL parenthesis nesting".to_owned(),
                    limit: 64,
                })?;
            if depth > 64 {
                return Err(DocsightError::ResourceLimit {
                    resource: "DQL parenthesis nesting".to_owned(),
                    limit: 64,
                });
            }
        } else if character == ')' {
            if depth == 0 {
                return Ok((&input[..index], &input[index + 1..]));
            }
            depth -= 1;
        }
    }
    invalid_query("spatial relation is missing a closing ')'")
}

fn parse_points(input: &str) -> Result<f32, DocsightError> {
    let Some(value) = input.strip_suffix("pt") else {
        return invalid_query("spatial distances must use the 'pt' unit");
    };
    let value = value.trim();
    let points = value
        .parse::<f32>()
        .map_err(|_| DocsightError::InvalidArgument {
            message: "spatial distance must be a finite positive number".to_owned(),
        })?;
    if !points.is_finite() || points <= 0.0 {
        return invalid_query("spatial distance must be a finite positive number");
    }
    Ok(points)
}

fn validate_object_id(value: &str) -> Result<(), DocsightError> {
    if value.is_empty()
        || !value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return invalid_query("distance-to requires a canonical object ID");
    }
    Ok(())
}

fn invalid_query<T>(message: &str) -> Result<T, DocsightError> {
    Err(DocsightError::InvalidArgument {
        message: format!("invalid DQL: {message}"),
    })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverviewCounts {
    pub blocks: usize,
    pub headings: usize,
    pub tables: usize,
    pub figures: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OverviewResult {
    pub format: DocumentFormat,
    pub page_count: usize,
    pub counts: OverviewCounts,
    pub total_landmarks: usize,
    pub landmarks: Vec<SemanticObject>,
}

pub fn overview(document: &Document) -> Result<OverviewResult, DocsightError> {
    let landmarks = collect_matching_candidates(document, None, |kind, _, _, _, _| {
        matches!(
            kind,
            SemanticKind::Heading | SemanticKind::Table | SemanticKind::Figure
        )
    })?
    .into_iter()
    .map(|candidate| candidate.object)
    .collect::<Vec<_>>();
    let total_landmarks = landmarks.len();
    Ok(OverviewResult {
        format: document.format,
        page_count: document.pages.len(),
        counts: OverviewCounts {
            blocks: document.blocks.len(),
            headings: document.headings().count(),
            tables: document.tables().count(),
            figures: document.figures().count(),
        },
        total_landmarks,
        landmarks,
    })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ViewportTarget {
    Object { id: ObjectId },
    PageRange { start_page: u32, end_page: u32 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewportRole {
    Target,
    PageRange,
    ParentHeading,
    Previous,
    Next,
    RelatedCaption,
    RelatedNote,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ViewportRelationship {
    pub role: ViewportRole,
    pub confidence: f32,
    pub provenance: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ViewportObject {
    pub object: SemanticObject,
    pub relationships: Vec<ViewportRelationship>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VisualReference {
    pub page: u32,
    pub bbox: Rect,
    pub dpi: u16,
    pub command: String,
    pub artifact_available: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticViewport {
    pub target: ViewportTarget,
    pub scope_pages: Vec<u32>,
    pub total_objects: usize,
    pub objects: Vec<ViewportObject>,
    pub visual_references: Vec<VisualReference>,
}

pub fn focus_object(
    document: &Document,
    object_id: &str,
    include_related: bool,
) -> Result<SemanticViewport, DocsightError> {
    let _ = check_semantic_object_count(document)?;
    let target = find_candidate_by_id(document, object_id)?.ok_or_else(|| {
        DocsightError::ObjectNotFound {
            object: object_id.to_owned(),
        }
    })?;
    let (target_page, target_bbox) =
        target
            .geometry()
            .ok_or_else(|| DocsightError::UnsupportedFeature {
                feature: format!(
                    "semantic viewport target {object_id} has no canonical page-point geometry"
                ),
            })?;
    let mut selected = BTreeMap::new();
    add_viewport_entry(
        &mut selected,
        &target,
        ViewportRelationship {
            role: ViewportRole::Target,
            confidence: 1.0,
            provenance: "explicit_object_id".to_owned(),
        },
    );
    if let Some(parent) = find_parent_heading_for_target(document, &target) {
        add_viewport_entry(
            &mut selected,
            &parent,
            ViewportRelationship {
                role: ViewportRole::ParentHeading,
                confidence: 0.75,
                provenance: "heading_level_and_reading_order".to_owned(),
            },
        );
    }
    let page_candidates = candidates_on_pages(document, PageRange::new(target_page, target_page)?)?;
    if let Some(position) = page_candidates
        .iter()
        .position(|candidate| candidate.object.id == target.object.id)
    {
        if let Some(previous) = position
            .checked_sub(1)
            .and_then(|index| page_candidates.get(index))
        {
            add_viewport_entry(
                &mut selected,
                previous,
                ViewportRelationship {
                    role: ViewportRole::Previous,
                    confidence: 1.0,
                    provenance: "canonical_reading_order".to_owned(),
                },
            );
        }
        if let Some(next) = page_candidates.get(position + 1) {
            add_viewport_entry(
                &mut selected,
                next,
                ViewportRelationship {
                    role: ViewportRole::Next,
                    confidence: 1.0,
                    provenance: "canonical_reading_order".to_owned(),
                },
            );
        }
    }
    if include_related {
        let refs: Vec<&Candidate> = page_candidates.iter().collect();
        if let Some(caption) = nearest_caption(&refs, &target, target_page, target_bbox) {
            add_viewport_entry(
                &mut selected,
                caption,
                ViewportRelationship {
                    role: ViewportRole::RelatedCaption,
                    confidence: 0.5,
                    provenance: "same_page_nearest_caption_geometry".to_owned(),
                },
            );
        }
        for note in page_candidates.iter().filter(|candidate| {
            candidate.object.kind == SemanticKind::Note
                && candidate.note_anchor_path.as_deref() == Some(target.object.source.as_str())
        }) {
            add_viewport_entry(
                &mut selected,
                note,
                ViewportRelationship {
                    role: ViewportRole::RelatedNote,
                    confidence: 1.0,
                    provenance: "source_anchor_path".to_owned(),
                },
            );
        }
    }
    let mut objects = selected.into_values().collect::<Vec<_>>();
    objects.sort_by(|left, right| {
        left.object
            .page
            .unwrap_or(u32::MAX)
            .cmp(&right.object.page.unwrap_or(u32::MAX))
            .then_with(|| left.object.reading_order.cmp(&right.object.reading_order))
            .then_with(|| left.object.id.cmp(&right.object.id))
    });
    let total_objects = objects.len();
    Ok(SemanticViewport {
        target: ViewportTarget::Object {
            id: target.object.id,
        },
        scope_pages: vec![target_page],
        total_objects,
        objects,
        visual_references: vec![visual_reference(target_page, target_bbox)],
    })
}

fn canonical_block_key(block: &Block) -> (u32, u32, ObjectId) {
    (
        block.page.unwrap_or(u32::MAX),
        block.reading_order,
        block.id,
    )
}

fn find_parent_heading_for_target(document: &Document, target: &Candidate) -> Option<Candidate> {
    let target_key = (
        target.object.page.unwrap_or(u32::MAX),
        target.object.reading_order,
        target.object.id,
    );
    let target_level = target.heading_level;
    document
        .blocks
        .iter()
        .filter(|block| {
            block.kind == BlockKind::Heading
                && canonical_block_key(block) < target_key
                && target_level.is_none_or(|tlevel| match &block.content {
                    BlockContent::Heading(heading) => heading.level < tlevel,
                    _ => false,
                })
        })
        .max_by_key(|block| canonical_block_key(block))
        .map(candidate_from_block)
}

struct BoundaryNeighbors {
    parent_heading: Option<Candidate>,
    previous: Option<Candidate>,
    next: Option<Candidate>,
}

fn find_boundary_neighbors(
    document: &Document,
    first_key: (u32, u32, ObjectId),
    last_key: (u32, u32, ObjectId),
) -> Result<BoundaryNeighbors, DocsightError> {
    let mut parent_heading: Option<&Block> = None;
    let mut prev_block: Option<&Block> = None;
    let mut next_block: Option<&Block> = None;
    for block in &document.blocks {
        let key = canonical_block_key(block);
        if key < first_key {
            if prev_block.is_none_or(|prev| key > canonical_block_key(prev)) {
                prev_block = Some(block);
            }
            if block.kind == BlockKind::Heading
                && parent_heading.is_none_or(|prev| key > canonical_block_key(prev))
            {
                parent_heading = Some(block);
            }
        } else if key > last_key && next_block.is_none_or(|next| key < canonical_block_key(next)) {
            next_block = Some(block);
        }
    }
    let mut prev_cand = prev_block.map(candidate_from_block);
    let mut next_cand = next_block.map(candidate_from_block);
    for page in &document.pages {
        let max_order = document
            .blocks_on_page(page.number)
            .map(|b| b.reading_order)
            .max()
            .unwrap_or(0);
        for (index, overlay) in page.overlays.iter().enumerate() {
            let idx = u32::try_from(index + 1).map_err(|_| DocsightError::ResourceLimit {
                resource: "page overlays".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
            let order = max_order
                .checked_add(idx)
                .ok_or_else(|| DocsightError::ResourceLimit {
                    resource: "page overlay reading order".to_owned(),
                    limit: u64::from(u32::MAX),
                })?;
            let key = (overlay.page, order, overlay.id);
            if key < first_key
                && prev_cand.as_ref().is_none_or(|prev| {
                    key > (
                        prev.object.page.unwrap_or(u32::MAX),
                        prev.object.reading_order,
                        prev.object.id,
                    )
                })
            {
                prev_cand = Some(candidate_from_overlay(overlay, order));
            } else if key > last_key
                && next_cand.as_ref().is_none_or(|next| {
                    key < (
                        next.object.page.unwrap_or(u32::MAX),
                        next.object.reading_order,
                        next.object.id,
                    )
                })
            {
                next_cand = Some(candidate_from_overlay(overlay, order));
            }
        }
    }
    Ok(BoundaryNeighbors {
        parent_heading: parent_heading.map(candidate_from_block),
        previous: prev_cand,
        next: next_cand,
    })
}

pub fn focus_pages(
    document: &Document,
    pages: PageRange,
) -> Result<SemanticViewport, DocsightError> {
    let scope_pages = document
        .pages
        .iter()
        .filter(|page| pages.contains(page.number))
        .map(|page| page.number)
        .collect::<Vec<_>>();
    if scope_pages.is_empty() {
        return Err(DocsightError::ObjectNotFound {
            object: format!("page range {}..{}", pages.start, pages.end),
        });
    }
    let page_candidates = candidates_on_pages(document, pages)?;
    let mut selected = BTreeMap::new();
    for candidate in &page_candidates {
        add_viewport_entry(
            &mut selected,
            candidate,
            ViewportRelationship {
                role: ViewportRole::PageRange,
                confidence: 1.0,
                provenance: "explicit_page_range".to_owned(),
            },
        );
    }
    if let (Some(first), Some(last)) = (page_candidates.first(), page_candidates.last()) {
        let first_key = (
            first.object.page.unwrap_or(u32::MAX),
            first.object.reading_order,
            first.object.id,
        );
        let last_key = (
            last.object.page.unwrap_or(u32::MAX),
            last.object.reading_order,
            last.object.id,
        );
        let BoundaryNeighbors {
            parent_heading: parent,
            previous,
            next,
        } = find_boundary_neighbors(document, first_key, last_key)?;
        if let Some(parent) = parent {
            add_viewport_entry(
                &mut selected,
                &parent,
                ViewportRelationship {
                    role: ViewportRole::ParentHeading,
                    confidence: 0.75,
                    provenance: "heading_reading_order_before_page_range".to_owned(),
                },
            );
        }
        if let Some(previous) = previous {
            add_viewport_entry(
                &mut selected,
                &previous,
                ViewportRelationship {
                    role: ViewportRole::Previous,
                    confidence: 1.0,
                    provenance: "canonical_reading_order".to_owned(),
                },
            );
        }
        if let Some(next) = next {
            add_viewport_entry(
                &mut selected,
                &next,
                ViewportRelationship {
                    role: ViewportRole::Next,
                    confidence: 1.0,
                    provenance: "canonical_reading_order".to_owned(),
                },
            );
        }
    }
    let mut objects = selected.into_values().collect::<Vec<_>>();
    objects.sort_by(|left, right| {
        left.object
            .page
            .unwrap_or(u32::MAX)
            .cmp(&right.object.page.unwrap_or(u32::MAX))
            .then_with(|| left.object.reading_order.cmp(&right.object.reading_order))
            .then_with(|| left.object.id.cmp(&right.object.id))
    });
    let total_objects = objects.len();
    let visual_references = document
        .pages
        .iter()
        .filter(|page| pages.contains(page.number))
        .map(|page| {
            Rect::new(0.0, 0.0, page.width_pt, page.height_pt)
                .map(|bbox| visual_reference(page.number, bbox))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(SemanticViewport {
        target: ViewportTarget::PageRange {
            start_page: pages.start,
            end_page: pages.end,
        },
        scope_pages,
        total_objects,
        objects,
        visual_references,
    })
}

fn add_viewport_entry(
    entries: &mut BTreeMap<String, ViewportObject>,
    candidate: &Candidate,
    relationship: ViewportRelationship,
) {
    entries
        .entry(candidate.object.id.to_string())
        .and_modify(|entry| entry.relationships.push(relationship.clone()))
        .or_insert_with(|| ViewportObject {
            object: candidate.object.clone(),
            relationships: vec![relationship],
        });
}

fn visual_reference(page: u32, bbox: Rect) -> VisualReference {
    VisualReference {
        page,
        bbox,
        dpi: 36,
        command: "crop".to_owned(),
        artifact_available: false,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum PeekTarget {
    Page { page: u32 },
    PageRange { start_page: u32, end_page: u32 },
    Object { id: ObjectId },
    Section { index: u32, id: ObjectId },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PeekResult {
    pub target: PeekTarget,
    pub scope_pages: Vec<u32>,
    pub total_objects: usize,
    pub objects: Vec<ViewportObject>,
}

pub fn peek_object(
    document: &Document,
    object_id: &str,
    include_related: bool,
) -> Result<PeekResult, DocsightError> {
    let viewport = context_neighborhood(document, object_id, include_related)?;
    Ok(PeekResult {
        target: PeekTarget::Object {
            id: ObjectId::from_raw(object_id).map_err(|_| DocsightError::ObjectNotFound {
                object: object_id.to_owned(),
            })?,
        },
        scope_pages: viewport.scope_pages,
        total_objects: viewport.total_objects,
        objects: viewport.objects,
    })
}

pub fn peek_pages(document: &Document, pages: PageRange) -> Result<PeekResult, DocsightError> {
    let viewport = focus_pages(document, pages)?;
    let target = if pages.start == pages.end {
        PeekTarget::Page { page: pages.start }
    } else {
        PeekTarget::PageRange {
            start_page: pages.start,
            end_page: pages.end,
        }
    };
    Ok(PeekResult {
        target,
        scope_pages: viewport.scope_pages,
        total_objects: viewport.total_objects,
        objects: viewport.objects,
    })
}

pub fn peek_section(document: &Document, index: u32) -> Result<PeekResult, DocsightError> {
    if index == 0 {
        return Err(DocsightError::InvalidArgument {
            message: "peek --section uses one-based section indexes".to_owned(),
        });
    }
    if document.format == DocumentFormat::Pdf {
        return Err(DocsightError::UnsupportedFeature {
            feature: "peek section targeting for PDF documents".to_owned(),
        });
    }
    let section = document
        .sections
        .iter()
        .find(|section| section.section_index == index)
        .ok_or_else(|| DocsightError::ObjectNotFound {
            object: format!("section {index}"),
        })?;
    if document
        .pages
        .iter()
        .any(|page| page.section_index.is_none())
    {
        return Err(DocsightError::UnsupportedFeature {
            feature: "peek section page mapping for pages without a declared section".to_owned(),
        });
    }
    let pages = document.section_page_numbers(index)?;
    let (Some(first_page), Some(last_page)) = (pages.first().copied(), pages.last().copied())
    else {
        return Err(DocsightError::ObjectNotFound {
            object: format!("section {index} pages"),
        });
    };
    let mut result = peek_pages(document, PageRange::new(first_page, last_page)?)?;
    result.target = PeekTarget::Section {
        index,
        id: section.id,
    };
    Ok(result)
}

pub fn context_neighborhood(
    document: &Document,
    object_id: &str,
    include_related: bool,
) -> Result<SemanticViewport, DocsightError> {
    let _ = check_semantic_object_count(document)?;
    match find_candidate_by_id(document, object_id)? {
        Some(target) => candidate_neighborhood_lazy(document, &target, include_related),
        None => resolved_object_neighborhood_lazy(document, object_id, include_related),
    }
}

fn candidate_neighborhood_lazy(
    document: &Document,
    target: &Candidate,
    include_related: bool,
) -> Result<SemanticViewport, DocsightError> {
    let mut selected = BTreeMap::new();
    add_viewport_entry(
        &mut selected,
        target,
        ViewportRelationship {
            role: ViewportRole::Target,
            confidence: 1.0,
            provenance: "explicit_object_id".to_owned(),
        },
    );
    if let Some(parent) = find_parent_heading_for_target(document, target) {
        add_viewport_entry(
            &mut selected,
            &parent,
            ViewportRelationship {
                role: ViewportRole::ParentHeading,
                confidence: 0.75,
                provenance: "heading_level_and_reading_order".to_owned(),
            },
        );
    }
    if let Some(page) = target.object.page {
        let page_candidates = candidates_on_pages(document, PageRange::new(page, page)?)?;
        let refs: Vec<&Candidate> = page_candidates
            .iter()
            .filter(|candidate| candidate.object.geometry_on_page(page).is_some())
            .collect();
        if let Some(position) = refs
            .iter()
            .position(|candidate| candidate.object.id == target.object.id)
        {
            if let Some(previous) = position.checked_sub(1).and_then(|index| refs.get(index)) {
                add_viewport_entry(
                    &mut selected,
                    previous,
                    ViewportRelationship {
                        role: ViewportRole::Previous,
                        confidence: 1.0,
                        provenance: "canonical_reading_order".to_owned(),
                    },
                );
            }
            if let Some(next) = refs.get(position + 1) {
                add_viewport_entry(
                    &mut selected,
                    next,
                    ViewportRelationship {
                        role: ViewportRole::Next,
                        confidence: 1.0,
                        provenance: "canonical_reading_order".to_owned(),
                    },
                );
            }
        }
        if include_related {
            if let Some(target_geometry) = target.geometry()
                && let Some(caption) =
                    nearest_caption(&refs, target, target_geometry.0, target_geometry.1)
            {
                add_viewport_entry(
                    &mut selected,
                    caption,
                    ViewportRelationship {
                        role: ViewportRole::RelatedCaption,
                        confidence: 0.5,
                        provenance: "same_page_nearest_caption_geometry".to_owned(),
                    },
                );
            }
            for note in refs.iter().filter(|candidate| {
                candidate.object.kind == SemanticKind::Note
                    && candidate.note_anchor_path.as_deref() == Some(target.object.source.as_str())
            }) {
                add_viewport_entry(
                    &mut selected,
                    note,
                    ViewportRelationship {
                        role: ViewportRole::RelatedNote,
                        confidence: 1.0,
                        provenance: "source_anchor_path".to_owned(),
                    },
                );
            }
        }
    }
    let mut objects = selected.into_values().collect::<Vec<_>>();
    objects.sort_by(|left, right| {
        left.object
            .page
            .unwrap_or(u32::MAX)
            .cmp(&right.object.page.unwrap_or(u32::MAX))
            .then_with(|| left.object.reading_order.cmp(&right.object.reading_order))
            .then_with(|| left.object.id.cmp(&right.object.id))
    });
    let scope_pages = target.object.page.into_iter().collect::<Vec<_>>();
    let visual_references = target
        .geometry()
        .map(|(page, bbox)| vec![visual_reference(page, bbox)])
        .unwrap_or_default();
    Ok(SemanticViewport {
        target: ViewportTarget::Object {
            id: target.object.id,
        },
        scope_pages,
        total_objects: objects.len(),
        objects,
        visual_references,
    })
}

fn resolved_object_neighborhood_lazy(
    document: &Document,
    object_id: &str,
    include_related: bool,
) -> Result<SemanticViewport, DocsightError> {
    let object =
        document
            .resolve_object(object_id)?
            .ok_or_else(|| DocsightError::ObjectNotFound {
                object: object_id.to_owned(),
            })?;
    let anchor = anchor_block_for_object(document, &object).map(candidate_from_block);
    let target = resolved_semantic_object_lazy(document, &object, anchor.as_ref())?;

    let mut viewport = match &anchor {
        Some(anchor) => candidate_neighborhood_lazy(document, anchor, include_related)?,
        None => SemanticViewport {
            target: ViewportTarget::Object { id: target.id },
            scope_pages: Vec::new(),
            total_objects: 0,
            objects: Vec::new(),
            visual_references: Vec::new(),
        },
    };

    for entry in &mut viewport.objects {
        entry
            .relationships
            .retain(|relationship| relationship.role != ViewportRole::Target);
    }
    viewport
        .objects
        .retain(|entry| !entry.relationships.is_empty());
    viewport.objects.push(ViewportObject {
        object: target.clone(),
        relationships: vec![ViewportRelationship {
            role: ViewportRole::Target,
            confidence: 1.0,
            provenance: "explicit_object_id".to_owned(),
        }],
    });
    viewport.objects.sort_by(|left, right| {
        left.object
            .page
            .unwrap_or(u32::MAX)
            .cmp(&right.object.page.unwrap_or(u32::MAX))
            .then_with(|| left.object.reading_order.cmp(&right.object.reading_order))
            .then_with(|| left.object.id.cmp(&right.object.id))
    });
    viewport.target = ViewportTarget::Object { id: target.id };
    viewport.scope_pages = target.page.into_iter().collect();
    viewport.total_objects = viewport.objects.len();
    viewport.visual_references = match (target.page, target.bbox) {
        (Some(page), Some(bbox)) => vec![visual_reference(page, bbox)],
        _ => Vec::new(),
    };
    Ok(viewport)
}

fn anchor_block_for_object<'a>(
    document: &'a Document,
    object: &DocumentObject<'a>,
) -> Option<&'a Block> {
    if let Some(anchor) = object.anchor_block() {
        return Some(anchor);
    }
    let DocumentObject::Hyperlink(link) = object else {
        return None;
    };
    let anchor_path = link.anchor_path.as_deref()?;
    document
        .blocks
        .iter()
        .find(|block| block.source.path == anchor_path)
}

fn resolved_semantic_object_lazy(
    document: &Document,
    object: &DocumentObject<'_>,
    anchor: Option<&Candidate>,
) -> Result<SemanticObject, DocsightError> {
    let (z_index, reading_order) = match anchor {
        Some(anchor) => (anchor.object.z_index, anchor.object.reading_order),
        None => (1, floating_reading_order(document, object)?),
    };
    let text = object.text();
    let (text_snippet, text_truncated) = semantic_snippet(&text);
    Ok(SemanticObject {
        id: *object.id(),
        kind: semantic_kind_of(object),
        page: object
            .page()
            .or_else(|| anchor.and_then(|anchor| anchor.object.page)),
        bbox: object.bbox(),
        z_index,
        reading_order,
        source: object.source().path.clone(),
        confidence: object.confidence(),
        text_snippet,
        text_truncated,
        continuations: object.continuations().to_vec(),
    })
}

fn floating_reading_order(
    document: &Document,
    object: &DocumentObject<'_>,
) -> Result<u32, DocsightError> {
    let page = object.page().unwrap_or(0);
    let block_order = document
        .blocks_on_page(page)
        .map(|block| block.reading_order)
        .max()
        .unwrap_or(0);
    let overlays = document
        .page(page)
        .map(|record| record.overlays.len())
        .unwrap_or(0);
    let link_position = document
        .links
        .iter()
        .filter(|link| link.page == Some(page))
        .position(|link| link.id == *object.id())
        .unwrap_or(0);
    let offset = overlays
        .checked_add(link_position)
        .and_then(|value| value.checked_add(1))
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "page floating object reading order".to_owned(),
            limit: u64::from(u32::MAX),
        })?;
    block_order
        .checked_add(offset)
        .ok_or_else(|| DocsightError::ResourceLimit {
            resource: "page floating object reading order".to_owned(),
            limit: u64::from(u32::MAX),
        })
}

fn semantic_kind_of(object: &DocumentObject<'_>) -> SemanticKind {
    match object {
        DocumentObject::Block { block, .. } => block.kind.into(),
        DocumentObject::TableCell { .. } => SemanticKind::TableCell,
        DocumentObject::Overlay(overlay) => overlay.kind.into(),
        DocumentObject::Hyperlink(_) => SemanticKind::Hyperlink,
    }
}

fn nearest_caption<'a>(
    page_candidates: &[&'a Candidate],
    target: &Candidate,
    page: u32,
    target_bbox: Rect,
) -> Option<&'a Candidate> {
    page_candidates
        .iter()
        .copied()
        .filter(|candidate| {
            candidate.object.id != target.object.id
                && selector_kind_matches(candidate, SelectorKind::Caption)
                && candidate.object.geometry_on_page(page).is_some()
        })
        .min_by(|left, right| {
            let left_distance = left
                .object
                .geometry_on_page(page)
                .map(|bbox| rect_distance(target_bbox, bbox))
                .unwrap_or(f64::INFINITY);
            let right_distance = right
                .object
                .geometry_on_page(page)
                .map(|bbox| rect_distance(target_bbox, bbox))
                .unwrap_or(f64::INFINITY);
            left_distance
                .total_cmp(&right_distance)
                .then_with(|| canonical_candidate_cmp(left, right))
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveStatus {
    Resolved,
    LowConfidence,
    Ambiguous,
    NoMatch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveReasonCode {
    ExplicitObjectId,
    DirectText,
    TokenOverlap,
    KindConstraint,
    CaptionText,
    HeadingText,
    PageConstraint,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolveReason {
    pub code: ResolveReasonCode,
    pub score: f64,
    pub weight: f64,
    pub contribution: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TextMatch {
    pub start_char: usize,
    pub end_char: usize,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolveCandidate {
    pub object: SemanticObject,
    pub score: f64,
    pub reasons: Vec<ResolveReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_range: Option<TextMatch>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolveQuery {
    pub text: String,
    pub normalized_text: String,
    pub tokens: Vec<String>,
    pub matching: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<SemanticKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<PageRange>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolveResult {
    pub query: ResolveQuery,
    pub status: ResolveStatus,
    pub total_candidates: usize,
    pub candidates: Vec<ResolveCandidate>,
}

pub fn resolve(
    document: &Document,
    text: &str,
    kind: Option<SemanticKind>,
    pages: Option<PageRange>,
) -> Result<ResolveResult, DocsightError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(DocsightError::InvalidArgument {
            message: "resolve --text must not be empty".to_owned(),
        });
    }
    let normalized_query = normalize_lexical(text);
    if normalized_query.is_empty() {
        return Err(DocsightError::InvalidArgument {
            message: "resolve --text must contain letters or numbers".to_owned(),
        });
    }
    let _ = check_semantic_object_count(document)?;
    let query_projection = QueryLexicalProjection::new(text);
    let filtered_candidates =
        collect_matching_candidates(document, pages, |cand_kind, _, _, _, _| {
            kind.is_none_or(|wanted| cand_kind == wanted)
        })?;
    struct CaptionEntry {
        id: ObjectId,
        geometries: Vec<(u32, Rect)>,
        projection: LexicalProjection,
    }
    let captions: Vec<CaptionEntry> = if filtered_candidates.is_empty() {
        Vec::new()
    } else {
        document
            .blocks
            .iter()
            .filter(|block| {
                block.kind == BlockKind::Paragraph
                    && matches!(&block.content, BlockContent::Paragraph(p) if p.style_id.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("caption")))
            })
            .map(|block| {
                let text = block.text();
                CaptionEntry {
                    id: block.id,
                    geometries: block.fragments().collect(),
                    projection: LexicalProjection::new(&text),
                }
            })
            .collect()
    };
    let mut heading_order: Vec<(&Block, (u32, u32, ObjectId))> = document
        .blocks
        .iter()
        .filter(|block| block.kind == BlockKind::Heading)
        .map(|block| (block, canonical_block_key(block)))
        .collect();
    heading_order.sort_by_key(|(_, key)| *key);
    let mut heading_lexical_cache: FxHashMap<ObjectId, LexicalProjection> = FxHashMap::default();
    let mut ranked = filtered_candidates
        .iter()
        .filter_map(|candidate| {
            let candidate_projection = LexicalProjection::new(&candidate.search_text);
            let candidate_geometries = candidate.geometries(None);
            let candidate_key = (
                candidate.object.page.unwrap_or(u32::MAX),
                candidate.object.reading_order,
                candidate.object.id,
            );
            let prev_heading = heading_order
                .partition_point(|(_, key)| *key < candidate_key)
                .checked_sub(1)
                .map(|idx| heading_order[idx].0);
            let heading_score = prev_heading
                .map(|heading| {
                    let h_proj = heading_lexical_cache
                        .entry(heading.id)
                        .or_insert_with(|| LexicalProjection::new(&heading.text()));
                    let score = lexical_relation_projected(&query_projection, h_proj);
                    (score, (score > 0.0).then(|| heading.id.to_string()))
                })
                .unwrap_or((0.0, None));
            let caption_score = if candidate_geometries.is_empty() {
                (0.0, None)
            } else {
                captions
                    .iter()
                    .filter_map(|caption| {
                        if caption.id == candidate.object.id {
                            return None;
                        }
                        let lexical =
                            lexical_relation_projected(&query_projection, &caption.projection);
                        if lexical == 0.0 {
                            return None;
                        }
                        let distance = candidate_geometries
                            .iter()
                            .flat_map(|(page, candidate_bbox)| {
                                caption
                                    .geometries
                                    .iter()
                                    .filter(move |(caption_page, _)| page == caption_page)
                                    .map(move |(_, caption_bbox)| {
                                        rect_distance(*candidate_bbox, *caption_bbox)
                                    })
                            })
                            .min_by(f64::total_cmp);
                        let proximity =
                            distance.map_or(0.5, |distance| 1.0 / (1.0 + distance / 72.0));
                        Some((lexical * proximity, caption.id))
                    })
                    .max_by(|(left_score, left_id), (right_score, right_id)| {
                        left_score
                            .total_cmp(right_score)
                            .then_with(|| right_id.cmp(left_id))
                    })
                    .map(|(score, caption_id)| (score, Some(caption_id.to_string())))
                    .unwrap_or((0.0, None))
            };
            score_candidate_lazy(
                candidate,
                &candidate_projection,
                caption_score,
                heading_score,
                &query_projection,
                kind,
                pages,
            )
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| semantic_object_cmp(&left.object, &right.object))
    });
    let status = match ranked.as_slice() {
        [] => ResolveStatus::NoMatch,
        [first, ..] if first.score < RESOLVE_THRESHOLD => ResolveStatus::LowConfidence,
        [first, second, ..] if first.score - second.score <= RESOLVE_AMBIGUITY_MARGIN => {
            ResolveStatus::Ambiguous
        }
        _ => ResolveStatus::Resolved,
    };
    Ok(ResolveResult {
        query: ResolveQuery {
            text: text.to_owned(),
            tokens: normalized_query
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            normalized_text: normalized_query,
            matching: RESOLVE_MATCHING.to_owned(),
            kind,
            pages,
        },
        status,
        total_candidates: ranked.len(),
        candidates: ranked,
    })
}

#[allow(clippy::too_many_arguments)]
fn score_candidate_lazy(
    candidate: &Candidate,
    candidate_projection: &LexicalProjection,
    (caption_score, caption_evidence): (f64, Option<String>),
    (heading_score, heading_evidence): (f64, Option<String>),
    query_projection: &QueryLexicalProjection,
    kind: Option<SemanticKind>,
    pages: Option<PageRange>,
) -> Option<ResolveCandidate> {
    let contains_normalized = candidate_projection
        .normalized
        .contains(&query_projection.normalized);
    let matched_range = if contains_normalized {
        find_casefold_lazy(&candidate.search_text, query_projection)
            .or_else(|| find_normalized_lazy(&candidate.search_text, query_projection))
    } else {
        None
    };
    let direct_score = if candidate_projection.normalized == query_projection.normalized {
        1.0
    } else if contains_normalized || matched_range.is_some() {
        0.9
    } else {
        0.0
    };
    let token_score = token_overlap_query(query_projection, candidate_projection);
    if direct_score == 0.0 && token_score == 0.0 && caption_score == 0.0 && heading_score == 0.0 {
        return None;
    }
    let mut reasons = vec![
        resolve_reason(
            ResolveReasonCode::DirectText,
            direct_score,
            0.5,
            matched_range
                .as_ref()
                .map(|_| "normalized_substring".to_owned()),
        ),
        resolve_reason(
            ResolveReasonCode::TokenOverlap,
            token_score,
            0.2,
            (token_score > 0.0).then(|| "normalized_alphanumeric_tokens".to_owned()),
        ),
        resolve_reason(
            ResolveReasonCode::CaptionText,
            caption_score,
            0.15,
            caption_evidence,
        ),
        resolve_reason(
            ResolveReasonCode::HeadingText,
            heading_score,
            0.1,
            heading_evidence,
        ),
    ];
    if kind.is_some() {
        reasons.push(resolve_reason(
            ResolveReasonCode::KindConstraint,
            1.0,
            0.03,
            Some(format!("{:?}", candidate.object.kind).to_lowercase()),
        ));
    }
    if pages.is_some() {
        let matched_page = pages.and_then(|range| {
            candidate
                .object
                .fragments()
                .into_iter()
                .map(|(page, _)| page)
                .find(|page| range.contains(*page))
        });
        reasons.push(resolve_reason(
            ResolveReasonCode::PageConstraint,
            1.0,
            0.02,
            matched_page.map(|page| format!("page:{page}")),
        ));
    }
    let score = round_score(reasons.iter().map(|reason| reason.contribution).sum());
    if score == 0.0 {
        return None;
    }
    Some(ResolveCandidate {
        object: candidate.object.clone(),
        score,
        reasons,
        matched_range,
    })
}

fn resolve_reason(
    code: ResolveReasonCode,
    score: f64,
    weight: f64,
    evidence: Option<String>,
) -> ResolveReason {
    ResolveReason {
        code,
        score: round_score(score),
        weight,
        contribution: round_score(score * weight),
        evidence,
    }
}

fn lexical_relation_projected(query: &QueryLexicalProjection, text: &LexicalProjection) -> f64 {
    if query.normalized.is_empty() || text.normalized.is_empty() {
        return 0.0;
    }
    if text.normalized == query.normalized {
        1.0
    } else if text.normalized.contains(&query.normalized)
        || query.normalized.contains(&text.normalized)
    {
        0.9
    } else {
        token_overlap_query(query, text)
    }
}

fn fold_diacritic(character: char) -> Option<char> {
    if matches!(character, '\u{0300}'..='\u{036f}') {
        return None;
    }
    Some(match character {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ď' | 'đ' | 'ð' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'ĥ' | 'ħ' => 'h',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ĵ' => 'j',
        'ķ' | 'ĸ' => 'k',
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' | 'ŉ' | 'ŋ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' => 's',
        'ţ' | 'ť' | 'ŧ' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ŵ' => 'w',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        other => other,
    })
}

fn normalize_lexical(value: &str) -> String {
    let mut normalized = String::new();
    let mut pending_space = false;
    for character in value
        .chars()
        .flat_map(char::to_lowercase)
        .filter_map(fold_diacritic)
    {
        if character.is_alphanumeric() {
            if pending_space && !normalized.is_empty() {
                normalized.push(' ');
            }
            normalized.push(character);
            pending_space = false;
        } else {
            pending_space = true;
        }
    }
    normalized
}

fn token_overlap_query(query: &QueryLexicalProjection, text: &LexicalProjection) -> f64 {
    if query.tokens.is_empty() {
        return 0.0;
    }
    let matches = query.tokens.intersection(&text.tokens).count();
    matches as f64 / query.tokens.len() as f64
}

fn find_casefold_lazy(text: &str, query_projection: &QueryLexicalProjection) -> Option<TextMatch> {
    if query_projection.casefolded.is_empty() {
        return None;
    }
    let (casefolded, casefold_map) = casefold_chars(text);
    if query_projection.casefolded.len() > casefolded.len() {
        return None;
    }
    let start = casefolded
        .windows(query_projection.casefolded.len())
        .position(|window| window == query_projection.casefolded.as_slice())?;
    let start_char = *casefold_map.get(start)?;
    let end_char = casefold_map
        .get(start + query_projection.casefolded.len() - 1)?
        .checked_add(1)?;
    let matched = text
        .chars()
        .skip(start_char)
        .take(end_char - start_char)
        .collect();
    Some(TextMatch {
        start_char,
        end_char,
        text: matched,
    })
}

fn find_normalized_lazy(
    text: &str,
    query_projection: &QueryLexicalProjection,
) -> Option<TextMatch> {
    if query_projection.normalized_chars.is_empty() {
        return None;
    }
    let (normalized_chars, normalized_map) = normalized_chars_with_map(text);
    if query_projection.normalized_chars.len() > normalized_chars.len() {
        return None;
    }
    let start = normalized_chars
        .windows(query_projection.normalized_chars.len())
        .position(|window| window == query_projection.normalized_chars.as_slice())?;
    let start_char = *normalized_map.get(start)?;
    let end_char = normalized_map
        .get(start + query_projection.normalized_chars.len() - 1)?
        .checked_add(1)?;
    let matched = text
        .chars()
        .skip(start_char)
        .take(end_char - start_char)
        .collect();
    Some(TextMatch {
        start_char,
        end_char,
        text: matched,
    })
}

fn normalized_chars_with_map(value: &str) -> (Vec<char>, Vec<usize>) {
    let mut normalized = Vec::new();
    let mut source_indices = Vec::new();
    let mut pending_space = false;
    for (index, character) in value.chars().enumerate() {
        for lowered in character.to_lowercase().filter_map(fold_diacritic) {
            if lowered.is_alphanumeric() {
                if pending_space && !normalized.is_empty() {
                    normalized.push(' ');
                    source_indices.push(index);
                }
                normalized.push(lowered);
                source_indices.push(index);
                pending_space = false;
            } else {
                pending_space = true;
            }
        }
    }
    (normalized, source_indices)
}

fn casefold_chars(value: &str) -> (Vec<char>, Vec<usize>) {
    let mut folded = Vec::new();
    let mut source_indices = Vec::new();
    for (index, character) in value.chars().enumerate() {
        for lowered in character.to_lowercase() {
            folded.push(lowered);
            source_indices.push(index);
        }
    }
    (folded, source_indices)
}

fn round_score(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

fn semantic_object_cmp(left: &SemanticObject, right: &SemanticObject) -> Ordering {
    left.page
        .unwrap_or(u32::MAX)
        .cmp(&right.page.unwrap_or(u32::MAX))
        .then_with(|| left.reading_order.cmp(&right.reading_order))
        .then_with(|| left.id.cmp(&right.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use docsight_core::{
        Block, BlockContinuation, DocumentMetadata, HeadingBlock, LayoutFlags, Overlay, Page,
        ParagraphBlock, SourceSpan, TableBlock, TableCell, TrackedChanges,
    };

    fn source(path: &str) -> SourceSpan {
        SourceSpan::new(path)
    }

    fn block(
        id: &str,
        kind: BlockKind,
        page: u32,
        bbox: Rect,
        reading_order: u32,
        content: BlockContent,
    ) -> Block {
        Block {
            id: ObjectId::from_raw(id).unwrap_or(ObjectId::EMPTY),
            kind,
            page: Some(page),
            bbox: Some(bbox),
            z_index: 0,
            reading_order,
            source: source("word/document.xml"),
            confidence: 1.0,
            flags: LayoutFlags::default(),
            format: Default::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content,
        }
    }

    fn document() -> Result<Document, DocsightError> {
        let heading = block(
            "h_revenue",
            BlockKind::Heading,
            1,
            Rect::new(10.0, 10.0, 100.0, 20.0)?,
            1,
            BlockContent::Heading(HeadingBlock {
                level: 1,
                text: "Revenue".to_owned(),
                style_id: Some("Heading1".to_owned()),
            }),
        );
        let paragraph = block(
            "p_intro",
            BlockKind::Paragraph,
            1,
            Rect::new(10.0, 24.0, 100.0, 34.0)?,
            2,
            BlockContent::Paragraph(ParagraphBlock {
                text: "Quarterly results".to_owned(),
                style_id: None,
            }),
        );
        let table = block(
            "tbl_revenue",
            BlockKind::Table,
            1,
            Rect::new(10.0, 40.0, 100.0, 80.0)?,
            3,
            BlockContent::Table(TableBlock {
                rows: 1,
                columns: 1,
                header_rows: 0,
                cells: Vec::new(),
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            }),
        );
        let table_paragraph = block(
            "p_table_cell",
            BlockKind::Paragraph,
            1,
            Rect::new(20.0, 50.0, 60.0, 60.0)?,
            4,
            BlockContent::Paragraph(ParagraphBlock {
                text: "Cell evidence".to_owned(),
                style_id: None,
            }),
        );
        let caption = block(
            "p_caption",
            BlockKind::Paragraph,
            1,
            Rect::new(10.0, 90.0, 100.0, 100.0)?,
            5,
            BlockContent::Paragraph(ParagraphBlock {
                text: "Figure caption".to_owned(),
                style_id: Some("Caption".to_owned()),
            }),
        );
        Ok(Document {
            version: docsight_core::IrVersion::current(),
            id: "doc_test".to_owned(),
            sha256: "0".repeat(64),
            format: DocumentFormat::Docx,
            size_bytes: 1,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: Vec::new(),
            pages: vec![Page {
                number: 1,
                width_pt: 120.0,
                height_pt: 120.0,
                rotation: 0,
                user_unit: 1.0,
                block_ids: vec![
                    heading.id,
                    paragraph.id,
                    table.id,
                    table_paragraph.id,
                    caption.id,
                ],
                section_index: None,
                continued_block_ids: Vec::new(),
                overlays: vec![Overlay {
                    id: ObjectId::from_raw("wm_page")?,
                    kind: OverlayKind::Watermark,
                    page: 1,
                    bbox: Some(Rect::new(10.0, 35.0, 100.0, 85.0)?),
                    text: "DRAFT".to_owned(),
                    source: source("word/header1.xml"),
                    subtype: None,
                    author: None,
                    subject: None,
                    modified: None,
                    in_reply_to: None,
                    quad_points: Vec::new(),
                }],
            }],
            blocks: vec![heading, paragraph, table, table_paragraph, caption],
            resources: Vec::new(),
            links: Vec::new(),
            comments: Vec::new(),
            tracked_changes: TrackedChanges::default(),
            warnings: Vec::new(),
            outlines: Vec::new(),
            page_labels: Vec::new(),
            structure_tree: Vec::new(),
            form_fields: Vec::new(),
            xmp_metadata: None,
            attachments: Vec::new(),
            bookmarks: Vec::new(),
            font_table: Vec::new(),
            custom_xml_parts: Vec::new(),
        })
    }

    #[test]
    fn query_below_uses_canonical_page_geometry() -> Result<(), Box<dyn std::error::Error>> {
        let result =
            execute_spatial_query(&document()?, "table below(heading contains(\"Revenue\"))")?;
        assert_eq!(result.result.total_matches, 1);
        assert_eq!(result.result.matches[0].object.id.as_str(), "tbl_revenue");
        assert_eq!(
            result.result.matches[0]
                .relation
                .as_ref()
                .ok_or("missing relation")?
                .anchor
                .as_str(),
            "h_revenue"
        );
        Ok(())
    }

    #[test]
    fn distance_query_requires_points() -> Result<(), Box<dyn std::error::Error>> {
        let result = execute_spatial_query(&document()?, "object distance-to(tbl_revenue) < 24px");
        assert!(matches!(result, Err(DocsightError::InvalidArgument { .. })));
        Ok(())
    }

    #[test]
    fn spatial_operators_return_explicit_anchor_relations() -> Result<(), Box<dyn std::error::Error>>
    {
        let document = document()?;
        let above = execute_spatial_query(&document, "paragraph above(table)")?;
        assert!(
            above
                .result
                .matches
                .iter()
                .any(|item| item.object.id.as_str() == "p_intro")
        );
        let inside = execute_spatial_query(&document, "paragraph inside(table)")?;
        assert!(
            inside
                .result
                .matches
                .iter()
                .any(|item| item.object.id.as_str() == "p_table_cell")
        );
        let overlaps = execute_spatial_query(&document, "table overlaps(watermark)")?;
        assert_eq!(overlaps.result.matches[0].object.id.as_str(), "tbl_revenue");
        assert_eq!(
            overlaps.result.matches[0]
                .relation
                .as_ref()
                .ok_or("missing relation")?
                .kind,
            QueryRelation::Overlaps
        );
        let nearest = execute_spatial_query(&document, "table nearest(caption)")?;
        assert_eq!(
            nearest.result.matches[0]
                .relation
                .as_ref()
                .ok_or("missing relation")?
                .anchor
                .as_str(),
            "p_caption"
        );
        Ok(())
    }

    #[test]
    fn page_scoped_queries_use_continuation_geometry() -> Result<(), Box<dyn std::error::Error>> {
        let mut document = document()?;
        document.blocks[0].continuations.push(BlockContinuation {
            page: 2,
            bbox: Rect::new(10.0, 10.0, 100.0, 20.0)?,
            text_start_char: 1,
        });
        document.blocks[1].continuations.push(BlockContinuation {
            page: 2,
            bbox: Rect::new(10.0, 30.0, 100.0, 40.0)?,
            text_start_char: 1,
        });
        document.pages.push(Page {
            number: 2,
            width_pt: 120.0,
            height_pt: 120.0,
            rotation: 0,
            user_unit: 1.0,
            block_ids: Vec::new(),
            section_index: None,
            continued_block_ids: vec![document.blocks[0].id, document.blocks[1].id],
            overlays: Vec::new(),
        });

        let spatial = execute_spatial_query(&document, "page[2] paragraph below(heading)")?;
        assert_eq!(spatial.result.total_matches, 1);
        assert_eq!(spatial.result.matches[0].object.id.as_str(), "p_intro");

        let resolved = resolve(
            &document,
            "Quarterly results",
            Some(SemanticKind::Paragraph),
            Some(PageRange::new(2, 2)?),
        )?;
        assert_eq!(resolved.total_candidates, 1);
        let page_reason = resolved.candidates[0]
            .reasons
            .iter()
            .find(|reason| reason.code == ResolveReasonCode::PageConstraint)
            .ok_or("page constraint reason")?;
        assert_eq!(page_reason.evidence.as_deref(), Some("page:2"));
        Ok(())
    }

    #[test]
    fn fuzz_spatial_dql_parser_never_panics() -> Result<(), Box<dyn std::error::Error>> {
        let document = document()?;
        let mut state = 0x9e37_79b9_u32;
        for length in 0..512 {
            let mut input = Vec::with_capacity(length);
            for _ in 0..length {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                input.push((state >> 24) as u8);
            }
            let input = String::from_utf8_lossy(&input);
            let _ = execute_spatial_query(&document, &input);
        }
        Ok(())
    }

    #[test]
    fn focus_includes_target_parent_and_neighbors() -> Result<(), Box<dyn std::error::Error>> {
        let result = focus_object(&document()?, "tbl_revenue", false)?;
        assert_eq!(result.scope_pages, vec![1]);
        assert!(result.objects.iter().any(|entry| {
            entry.object.id.as_str() == "tbl_revenue"
                && entry
                    .relationships
                    .iter()
                    .any(|relationship| relationship.role == ViewportRole::Target)
        }));
        assert!(result.objects.iter().any(|entry| {
            entry.object.id.as_str() == "h_revenue"
                && entry
                    .relationships
                    .iter()
                    .any(|relationship| relationship.role == ViewportRole::ParentHeading)
        }));
        assert_eq!(result.visual_references[0].dpi, 36);
        assert!(!result.visual_references[0].artifact_available);
        Ok(())
    }

    #[test]
    fn focus_page_range_keeps_empty_pages_addressable() -> Result<(), Box<dyn std::error::Error>> {
        let mut document = document()?;
        document.pages.push(Page {
            number: 2,
            width_pt: 120.0,
            height_pt: 120.0,
            rotation: 0,
            user_unit: 1.0,
            block_ids: Vec::new(),
            section_index: None,
            continued_block_ids: Vec::new(),
            overlays: Vec::new(),
        });
        let result = focus_pages(&document, PageRange::new(2, 2)?)?;
        assert_eq!(result.scope_pages, vec![2]);
        assert!(result.objects.is_empty());
        assert_eq!(result.visual_references[0].page, 2);
        Ok(())
    }

    #[test]
    fn focus_page_range_rejects_unbounded_existing_page_sets()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut document = document()?;
        for number in 2..=33 {
            document.pages.push(Page {
                number,
                width_pt: 120.0,
                height_pt: 120.0,
                rotation: 0,
                user_unit: 1.0,
                block_ids: Vec::new(),
                section_index: None,
                continued_block_ids: Vec::new(),
                overlays: Vec::new(),
            });
        }
        let result = focus_pages(&document, PageRange::new(1, 33)?)?;
        assert_eq!(result.scope_pages.len(), 33);
        Ok(())
    }

    #[test]
    fn resolve_ranks_direct_text_with_explainable_components()
    -> Result<(), Box<dyn std::error::Error>> {
        let result = resolve(
            &document()?,
            "quarterly-results",
            Some(SemanticKind::Paragraph),
            None,
        )?;
        assert_eq!(result.status, ResolveStatus::Resolved);
        assert_eq!(result.candidates[0].object.id.as_str(), "p_intro");
        assert!(result.candidates[0].matched_range.is_some());
        assert!(result.candidates[0].reasons.iter().any(|reason| {
            reason.code == ResolveReasonCode::DirectText && reason.contribution > 0.0
        }));
        assert!(result.candidates[0].reasons.iter().any(|reason| {
            reason.code == ResolveReasonCode::KindConstraint && reason.score == 1.0
        }));
        Ok(())
    }

    #[test]
    fn resolve_exposes_ties_and_absent_lexical_evidence() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut document = document()?;
        let mut duplicate = document.find_block("p_intro").ok_or("paragraph")?.clone();
        duplicate.id = ObjectId::from_raw("p_duplicate")?;
        duplicate.reading_order = 6;
        document.blocks.push(duplicate);
        let ambiguous = resolve(
            &document,
            "Quarterly results",
            Some(SemanticKind::Paragraph),
            None,
        )?;
        assert_eq!(ambiguous.status, ResolveStatus::Ambiguous);
        assert_eq!(ambiguous.candidates.len(), 2);

        let absent = resolve(
            &document,
            "nonexistent descriptor",
            Some(SemanticKind::Table),
            None,
        )?;
        assert_eq!(absent.status, ResolveStatus::NoMatch);
        assert!(absent.candidates.is_empty());
        Ok(())
    }

    #[test]
    fn resolve_single_weak_candidate_is_low_confidence() -> Result<(), Box<dyn std::error::Error>> {
        let paragraph = block(
            "p_due",
            BlockKind::Paragraph,
            1,
            Rect::new(10.0, 24.0, 100.0, 34.0)?,
            2,
            BlockContent::Paragraph(ParagraphBlock {
                text: "Date of issue January 1, 2026 Date due".to_owned(),
                style_id: None,
            }),
        );
        let mut document = document()?;
        document.blocks = vec![paragraph.clone()];
        document.pages[0].block_ids = vec![paragraph.id];
        let result = resolve(&document, "Amount due", None, None)?;
        assert_eq!(result.candidates.len(), 1);
        assert_eq!(result.status, ResolveStatus::LowConfidence);
        Ok(())
    }

    #[test]
    fn resolve_full_phrase_outranks_partial_word_match() -> Result<(), Box<dyn std::error::Error>> {
        let paragraph = block(
            "p_due",
            BlockKind::Paragraph,
            1,
            Rect::new(10.0, 24.0, 100.0, 34.0)?,
            2,
            BlockContent::Paragraph(ParagraphBlock {
                text: "Date of issue January 1, 2026 Date due".to_owned(),
                style_id: None,
            }),
        );
        let table = block(
            "tbl_due",
            BlockKind::Table,
            1,
            Rect::new(10.0, 40.0, 100.0, 80.0)?,
            3,
            BlockContent::Table(TableBlock {
                rows: 1,
                columns: 1,
                header_rows: 0,
                cells: vec![TableCell {
                    id: ObjectId::from_raw("cell_due")?,
                    row: 0,
                    column: 0,
                    row_span: 1,
                    column_span: 1,
                    bbox: None,
                    page: None,
                    continuations: Vec::new(),
                    format: Default::default(),
                    text: "Amount due".to_owned(),
                    blocks: Vec::new(),
                    source: source("pdf::page[1]::table::cell[0,0]"),
                }],
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: Some("ruled".to_owned()),
            }),
        );
        let mut document = document()?;
        document.blocks = vec![paragraph, table];
        document.pages[0].block_ids =
            vec![ObjectId::from_raw("p_due")?, ObjectId::from_raw("tbl_due")?];
        let result = resolve(&document, "Amount due", None, None)?;
        assert_eq!(result.status, ResolveStatus::Resolved);
        assert_eq!(result.candidates[0].object.id.as_str(), "tbl_due");
        Ok(())
    }

    #[test]
    fn peek_and_context_use_canonical_relationships_without_pixels()
    -> Result<(), Box<dyn std::error::Error>> {
        let document = document()?;
        let peek = peek_object(&document, "tbl_revenue", true)?;
        assert_eq!(
            peek.target,
            PeekTarget::Object {
                id: ObjectId::from_raw("tbl_revenue")?
            }
        );
        assert!(peek.objects.iter().any(|entry| {
            entry.object.id.as_str() == "h_revenue"
                && entry
                    .relationships
                    .iter()
                    .any(|relationship| relationship.role == ViewportRole::ParentHeading)
        }));
        let context = context_neighborhood(&document, "tbl_revenue", true)?;
        assert_eq!(context.visual_references.len(), 1);
        assert!(!context.visual_references[0].artifact_available);
        Ok(())
    }

    #[test]
    fn spatial_queries_with_sidecar_index_match_brute_force()
    -> Result<(), Box<dyn std::error::Error>> {
        let document = document()?;
        let raw = SpatialSidecarIndex::build(&document)?.to_bytes()?;
        let index = SpatialSidecarIndex::from_bytes(&raw)?;
        for query in [
            "paragraph below(heading)",
            "heading above(table)",
            "paragraph above(table)",
            "paragraph inside(table)",
            "table overlaps(watermark)",
            "table nearest(caption)",
            "paragraph nearest(table)",
            "object nearest(figure)",
        ] {
            let expected = execute_spatial_query(&document, query)?;
            let actual = execute_spatial_query_with_index(&document, query, &index)?;
            assert_eq!(actual, expected, "query={query}");
        }
        let mut wrong = document.clone();
        wrong.sha256 = "e".repeat(64);
        assert!(execute_spatial_query_with_index(&wrong, "heading above table", &index).is_err());
        Ok(())
    }

    #[test]
    fn spatial_queries_match_on_zero_area_and_boundary_touching_rects()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut doc = document()?;
        let line_top = block(
            "p_line_top",
            BlockKind::Paragraph,
            1,
            Rect {
                x0: 20.0,
                y0: 10.0,
                x1: 200.0,
                y1: 10.0,
            },
            1,
            BlockContent::Paragraph(ParagraphBlock {
                text: "top edge".to_owned(),
                style_id: None,
            }),
        );
        let line_bottom = block(
            "p_line_bottom",
            BlockKind::Paragraph,
            1,
            Rect {
                x0: 20.0,
                y0: 10.0,
                x1: 200.0,
                y1: 10.0,
            },
            2,
            BlockContent::Paragraph(ParagraphBlock {
                text: "same edge".to_owned(),
                style_id: None,
            }),
        );
        let box_container = block(
            "tbl_box",
            BlockKind::Table,
            1,
            Rect::new(10.0, 5.0, 220.0, 20.0)?,
            3,
            BlockContent::Table(TableBlock {
                rows: 1,
                columns: 1,
                header_rows: 0,
                cells: Vec::new(),
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: Some("ruled".to_owned()),
            }),
        );
        doc.blocks = vec![line_top, line_bottom, box_container];
        doc.pages[0].block_ids = vec![
            ObjectId::from_raw("p_line_top")?,
            ObjectId::from_raw("p_line_bottom")?,
            ObjectId::from_raw("tbl_box")?,
        ];
        let index = SpatialSidecarIndex::build(&doc)?;
        for query in [
            "paragraph above(paragraph)",
            "paragraph below(paragraph)",
            "paragraph inside(table)",
            "paragraph overlaps(table)",
            "paragraph nearest(table)",
        ] {
            let expected = execute_spatial_query(&doc, query)?;
            let actual = execute_spatial_query_with_index(&doc, query, &index)?;
            assert_eq!(actual, expected, "query={query}");
            if query == "paragraph above(paragraph)"
                || query == "paragraph below(paragraph)"
                || query == "paragraph inside(table)"
            {
                assert!(
                    !actual.result.matches.is_empty(),
                    "expected non-empty matches for {query}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn spatial_reader_matches_and_bypasses_cartesian_comparison_cap()
    -> Result<(), Box<dyn std::error::Error>> {
        let base_doc = document()?;
        let raw = SpatialSidecarIndex::build(&base_doc)?.to_bytes()?;
        let reader_src: std::sync::Arc<dyn docsight_core::ByteSource> =
            std::sync::Arc::new(docsight_core::MemByteSource::from(raw.as_slice()));
        let reader = SpatialSidecarReader::open(reader_src)?;
        for query in [
            "paragraph below(heading)",
            "heading above(table)",
            "paragraph above(table)",
            "paragraph inside(table)",
            "table overlaps(watermark)",
            "table nearest(caption)",
        ] {
            let expected = execute_spatial_query(&base_doc, query)?;
            let actual = execute_spatial_query_with_reader(&base_doc, query, &reader)?;
            assert_eq!(actual, expected, "query={query}");
        }

        let mut large_doc = base_doc;
        large_doc.blocks.clear();
        large_doc.pages[0].overlays.clear();
        large_doc.pages[0].block_ids.clear();
        large_doc.pages[0].width_pt = 20_000.0;
        large_doc.pages[0].height_pt = 20_000.0;
        for idx in 0..1_050_u32 {
            let x = (idx as f32) * 10.0;
            let p = block(
                &format!("p_{idx}"),
                BlockKind::Paragraph,
                1,
                Rect::new(x, 10.0, x + 5.0, 20.0)?,
                idx * 2 + 1,
                BlockContent::Paragraph(ParagraphBlock {
                    text: format!("p {idx}"),
                    style_id: None,
                }),
            );
            let t = block(
                &format!("tbl_{idx}"),
                BlockKind::Table,
                1,
                Rect::new(x, 40.0, x + 5.0, 60.0)?,
                idx * 2 + 2,
                BlockContent::Table(TableBlock {
                    rows: 1,
                    columns: 1,
                    header_rows: 0,
                    cells: Vec::new(),
                    column_widths_pt: None,
                    row_heights_pt: Vec::new(),
                    cant_split_rows: Vec::new(),
                    detector: None,
                }),
            );
            large_doc.pages[0].block_ids.push(p.id);
            large_doc.pages[0].block_ids.push(t.id);
            large_doc.blocks.push(p);
            large_doc.blocks.push(t);
        }
        let unindexed = execute_spatial_query(&large_doc, "paragraph above(table)")?;
        assert_eq!(unindexed.result.total_matches, 1_050);
        let large_raw = SpatialSidecarIndex::build(&large_doc)?.to_bytes()?;
        let large_src: std::sync::Arc<dyn docsight_core::ByteSource> =
            std::sync::Arc::new(docsight_core::MemByteSource::from(large_raw.as_slice()));
        let large_reader = SpatialSidecarReader::open(large_src)?;
        let indexed =
            execute_spatial_query_with_reader(&large_doc, "paragraph above(table)", &large_reader)?;
        assert_eq!(indexed.result.total_matches, 1_050);

        let mut tampered = large_raw;
        if let Some(last) = tampered.last_mut() {
            *last ^= 0x01;
        }
        let tampered_src: std::sync::Arc<dyn docsight_core::ByteSource> =
            std::sync::Arc::new(docsight_core::MemByteSource::from(tampered.as_slice()));
        let tampered_reader = SpatialSidecarReader::open(tampered_src)?;
        assert!(
            execute_spatial_query_with_reader(
                &large_doc,
                "paragraph above(table)",
                &tampered_reader,
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn resolve_scores_cross_page_captions() -> Result<(), Box<dyn std::error::Error>> {
        let mut doc = document()?;
        let table = block(
            "tbl_cross",
            BlockKind::Table,
            1,
            Rect::new(20.0, 40.0, 300.0, 120.0)?,
            10,
            BlockContent::Table(TableBlock {
                rows: 1,
                columns: 1,
                header_rows: 0,
                cells: vec![TableCell {
                    id: ObjectId::new("c", &doc.sha256, "tbl_cross/c0")?,
                    row: 0,
                    column: 0,
                    row_span: 1,
                    column_span: 1,
                    page: Some(1),
                    bbox: Some(Rect::new(20.0, 40.0, 300.0, 120.0)?),
                    continuations: Vec::new(),
                    format: Default::default(),
                    text: "Matrix values".to_owned(),
                    blocks: Vec::new(),
                    source: SourceSpan::new("tbl_cross/c0"),
                }],
                column_widths_pt: None,
                row_heights_pt: Vec::new(),
                cant_split_rows: Vec::new(),
                detector: None,
            }),
        );
        let caption = block(
            "cap_p2",
            BlockKind::Paragraph,
            2,
            Rect::new(20.0, 40.0, 300.0, 60.0)?,
            20,
            BlockContent::Paragraph(ParagraphBlock {
                text: "UniqueCrossPageCaptionLabel".to_owned(),
                style_id: Some("Caption".to_owned()),
            }),
        );
        doc.pages.push(Page {
            number: 2,
            width_pt: 612.0,
            height_pt: 792.0,
            rotation: 0,
            user_unit: 1.0,
            section_index: None,
            block_ids: vec![caption.id],
            continued_block_ids: Vec::new(),
            overlays: Vec::new(),
        });
        doc.pages[0].block_ids.push(table.id);
        let table_id = table.id;
        doc.blocks.push(table);
        doc.blocks.push(caption);

        let result = resolve(
            &doc,
            "UniqueCrossPageCaptionLabel",
            Some(SemanticKind::Table),
            Some(PageRange { start: 1, end: 1 }),
        )?;
        let candidate = result
            .candidates
            .iter()
            .find(|c| c.object.id == table_id)
            .ok_or("table candidate missing")?;
        let caption_reason = candidate
            .reasons
            .iter()
            .find(|r| r.code == ResolveReasonCode::CaptionText)
            .ok_or("caption reason missing")?;
        assert!((caption_reason.score - 0.5).abs() < 0.01);
        Ok(())
    }
}
