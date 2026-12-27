use crate::TextMatch;
use docsight_core::{
    Block, BlockContent, Diagnostic, DocsightError, Document, DocumentObject, ObjectId, Rect,
    SearchSidecarIndex, SearchSidecarReader, TableCell,
};
use memchr::memmem;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_FIND_REGEX_BYTES: usize = 1 << 20;
pub const MAX_FIND_REGEX_NEST_LIMIT: u32 = 64;
pub const MAX_FIND_MATCHES: usize = 100_000;
const MAX_FIND_NESTING: usize = 64;
const MATCH_CONTEXT_CHARS: usize = 60;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindMode {
    Literal,
    Regex,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindObjectKind {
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

#[derive(Clone, Debug)]
pub struct FindRequest {
    pub pattern: String,
    pub mode: FindMode,
    pub ignore_case: bool,
    pub kinds: BTreeSet<FindObjectKind>,
    pub pages: Option<(u32, u32)>,
    pub region: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FindMatch {
    pub object_id: ObjectId,
    pub kind: FindObjectKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_id: Option<ObjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<Rect>,
    pub matched: TextMatch,
    pub context_before: String,
    pub context_after: String,
    pub source: String,
    pub confidence: f32,
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FindSummary {
    pub pattern: String,
    pub mode: FindMode,
    pub ignore_case: bool,
    pub total_matches: usize,
    pub searched_objects: usize,
    pub geometry_unavailable_matches: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FindResult {
    pub pattern: String,
    pub mode: FindMode,
    pub ignore_case: bool,
    pub total_matches: usize,
    pub searched_objects: usize,
    pub geometry_unavailable_matches: usize,
    pub matches: Vec<FindMatch>,
}

struct FindWarningIndex<'a> {
    by_object: BTreeMap<ObjectId, Vec<&'a str>>,
    by_page: BTreeMap<u32, Vec<&'a str>>,
    global: Vec<&'a str>,
}

impl<'a> FindWarningIndex<'a> {
    fn new(warnings: &'a [Diagnostic]) -> Self {
        let mut by_object: BTreeMap<ObjectId, Vec<&str>> = BTreeMap::new();
        let mut by_page: BTreeMap<u32, Vec<&str>> = BTreeMap::new();
        let mut global = Vec::new();
        for warning in warnings {
            if let Some(object) = &warning.object {
                by_object
                    .entry(*object)
                    .or_default()
                    .push(warning.code.as_str());
            } else {
                if warning.page.is_none() {
                    global.push(warning.code.as_str());
                }
                if let Some(page) = warning.page {
                    by_page.entry(page).or_default().push(warning.code.as_str());
                }
            }
        }
        Self {
            by_object,
            by_page,
            global,
        }
    }

    fn codes(&self, object: &DocumentObject<'_>) -> BTreeSet<&'a str> {
        let mut codes = BTreeSet::new();
        if let Some(entries) = self.by_object.get(object.id()) {
            codes.extend(entries.iter().copied());
        }
        if let Some(container) = object.container()
            && let Some(entries) = self.by_object.get(&container.id)
        {
            codes.extend(entries.iter().copied());
        }
        codes.extend(self.global.iter().copied());
        if let Some(page) = object.page()
            && let Some(entries) = self.by_page.get(&page)
        {
            codes.extend(entries.iter().copied());
        }
        codes
    }
}

enum SearchIndexSource<'a> {
    InMemory(&'a SearchSidecarIndex),
    Reader(&'a SearchSidecarReader),
}

impl SearchIndexSource<'_> {
    fn verify_document_sha256(&self, expected: &str) -> Result<(), DocsightError> {
        match self {
            Self::InMemory(index) => index.verify_document_sha256(expected),
            Self::Reader(reader) => reader.verify_document_sha256(expected),
        }
    }

    fn entry_count(&self) -> usize {
        match self {
            Self::InMemory(index) => index.entries().len(),
            Self::Reader(reader) => reader.entry_count() as usize,
        }
    }

    fn candidate_indices_for_literal(
        &self,
        needle: &str,
    ) -> Result<Option<Vec<u32>>, DocsightError> {
        match self {
            Self::InMemory(index) => Ok(index.candidate_indices_for_literal(needle)),
            Self::Reader(reader) => reader.candidate_indices_for_literal(needle),
        }
    }

    fn verify_object_id(&self, doc_index: usize, expected: ObjectId) -> Result<(), DocsightError> {
        let actual = match self {
            Self::InMemory(index) => index
                .entries()
                .get(doc_index)
                .map(|entry| entry.object_id)
                .ok_or_else(|| DocsightError::VerificationFailed {
                    message: "search sidecar index object count mismatch".to_owned(),
                })?,
            Self::Reader(reader) => {
                let idx =
                    u32::try_from(doc_index).map_err(|_| DocsightError::VerificationFailed {
                        message: "search sidecar index object count mismatch".to_owned(),
                    })?;
                reader.read_entry(idx)?.object_id
            }
        };
        if actual != expected {
            return Err(DocsightError::VerificationFailed {
                message: "search sidecar index object identity mismatch".to_owned(),
            });
        }
        Ok(())
    }
}

pub fn find(document: &Document, request: &FindRequest) -> Result<FindResult, DocsightError> {
    find_with_limit(document, request, None)
}

pub fn find_with_limit(
    document: &Document,
    request: &FindRequest,
    max_matches: Option<usize>,
) -> Result<FindResult, DocsightError> {
    let mut matches = Vec::new();
    let summary = find_inner_streaming(
        document,
        request,
        None,
        0,
        max_matches,
        Some(&mut |matched| {
            matches.push(matched);
            Ok(true)
        }),
    )?;
    Ok(FindResult {
        pattern: summary.pattern,
        mode: summary.mode,
        ignore_case: summary.ignore_case,
        total_matches: summary.total_matches,
        searched_objects: summary.searched_objects,
        geometry_unavailable_matches: summary.geometry_unavailable_matches,
        matches,
    })
}

pub fn find_with_index(
    document: &Document,
    request: &FindRequest,
    index: &SearchSidecarIndex,
) -> Result<FindResult, DocsightError> {
    find_with_index_and_limit(document, request, index, None)
}

pub fn find_with_index_and_limit(
    document: &Document,
    request: &FindRequest,
    index: &SearchSidecarIndex,
    max_matches: Option<usize>,
) -> Result<FindResult, DocsightError> {
    let mut matches = Vec::new();
    let summary = find_inner_streaming(
        document,
        request,
        Some(SearchIndexSource::InMemory(index)),
        0,
        max_matches,
        Some(&mut |matched| {
            matches.push(matched);
            Ok(true)
        }),
    )?;
    Ok(FindResult {
        pattern: summary.pattern,
        mode: summary.mode,
        ignore_case: summary.ignore_case,
        total_matches: summary.total_matches,
        searched_objects: summary.searched_objects,
        geometry_unavailable_matches: summary.geometry_unavailable_matches,
        matches,
    })
}

pub fn find_with_reader(
    document: &Document,
    request: &FindRequest,
    reader: &SearchSidecarReader,
) -> Result<FindResult, DocsightError> {
    find_with_reader_and_limit(document, request, reader, None)
}

pub fn find_with_reader_and_limit(
    document: &Document,
    request: &FindRequest,
    reader: &SearchSidecarReader,
    max_matches: Option<usize>,
) -> Result<FindResult, DocsightError> {
    let mut matches = Vec::new();
    let summary = find_inner_streaming(
        document,
        request,
        Some(SearchIndexSource::Reader(reader)),
        0,
        max_matches,
        Some(&mut |matched| {
            matches.push(matched);
            Ok(true)
        }),
    )?;
    Ok(FindResult {
        pattern: summary.pattern,
        mode: summary.mode,
        ignore_case: summary.ignore_case,
        total_matches: summary.total_matches,
        searched_objects: summary.searched_objects,
        geometry_unavailable_matches: summary.geometry_unavailable_matches,
        matches,
    })
}

pub fn find_summary(
    document: &Document,
    request: &FindRequest,
) -> Result<FindSummary, DocsightError> {
    find_summary_with_limit(document, request, None)
}

pub fn find_summary_with_limit(
    document: &Document,
    request: &FindRequest,
    max_matches: Option<usize>,
) -> Result<FindSummary, DocsightError> {
    find_inner_streaming(document, request, None, 0, max_matches, None)
}

pub fn find_summary_with_index(
    document: &Document,
    request: &FindRequest,
    index: &SearchSidecarIndex,
) -> Result<FindSummary, DocsightError> {
    find_summary_with_index_with_limit(document, request, index, None)
}

pub fn find_summary_with_index_with_limit(
    document: &Document,
    request: &FindRequest,
    index: &SearchSidecarIndex,
    max_matches: Option<usize>,
) -> Result<FindSummary, DocsightError> {
    find_inner_streaming(
        document,
        request,
        Some(SearchIndexSource::InMemory(index)),
        0,
        max_matches,
        None,
    )
}

pub fn find_summary_with_reader(
    document: &Document,
    request: &FindRequest,
    reader: &SearchSidecarReader,
) -> Result<FindSummary, DocsightError> {
    find_summary_with_reader_with_limit(document, request, reader, None)
}

pub fn find_summary_with_reader_with_limit(
    document: &Document,
    request: &FindRequest,
    reader: &SearchSidecarReader,
    max_matches: Option<usize>,
) -> Result<FindSummary, DocsightError> {
    find_inner_streaming(
        document,
        request,
        Some(SearchIndexSource::Reader(reader)),
        0,
        max_matches,
        None,
    )
}

pub fn find_streaming<F>(
    document: &Document,
    request: &FindRequest,
    skip_matches: usize,
    on_match: F,
) -> Result<FindSummary, DocsightError>
where
    F: FnMut(FindMatch) -> Result<bool, DocsightError>,
{
    find_streaming_with_limit(document, request, skip_matches, None, on_match)
}

pub fn find_streaming_with_limit<F>(
    document: &Document,
    request: &FindRequest,
    skip_matches: usize,
    max_matches: Option<usize>,
    mut on_match: F,
) -> Result<FindSummary, DocsightError>
where
    F: FnMut(FindMatch) -> Result<bool, DocsightError>,
{
    find_inner_streaming(
        document,
        request,
        None,
        skip_matches,
        max_matches,
        Some(&mut on_match),
    )
}

pub fn find_with_index_streaming<F>(
    document: &Document,
    request: &FindRequest,
    index: &SearchSidecarIndex,
    skip_matches: usize,
    on_match: F,
) -> Result<FindSummary, DocsightError>
where
    F: FnMut(FindMatch) -> Result<bool, DocsightError>,
{
    find_with_index_streaming_with_limit(document, request, index, skip_matches, None, on_match)
}

pub fn find_with_index_streaming_with_limit<F>(
    document: &Document,
    request: &FindRequest,
    index: &SearchSidecarIndex,
    skip_matches: usize,
    max_matches: Option<usize>,
    mut on_match: F,
) -> Result<FindSummary, DocsightError>
where
    F: FnMut(FindMatch) -> Result<bool, DocsightError>,
{
    find_inner_streaming(
        document,
        request,
        Some(SearchIndexSource::InMemory(index)),
        skip_matches,
        max_matches,
        Some(&mut on_match),
    )
}

pub fn find_with_reader_streaming<F>(
    document: &Document,
    request: &FindRequest,
    reader: &SearchSidecarReader,
    skip_matches: usize,
    on_match: F,
) -> Result<FindSummary, DocsightError>
where
    F: FnMut(FindMatch) -> Result<bool, DocsightError>,
{
    find_with_reader_streaming_with_limit(document, request, reader, skip_matches, None, on_match)
}

pub fn find_with_reader_streaming_with_limit<F>(
    document: &Document,
    request: &FindRequest,
    reader: &SearchSidecarReader,
    skip_matches: usize,
    max_matches: Option<usize>,
    mut on_match: F,
) -> Result<FindSummary, DocsightError>
where
    F: FnMut(FindMatch) -> Result<bool, DocsightError>,
{
    find_inner_streaming(
        document,
        request,
        Some(SearchIndexSource::Reader(reader)),
        skip_matches,
        max_matches,
        Some(&mut on_match),
    )
}

type MatchCallback<'a> = &'a mut dyn FnMut(FindMatch) -> Result<bool, DocsightError>;

fn find_inner_streaming(
    document: &Document,
    request: &FindRequest,
    index: Option<SearchIndexSource<'_>>,
    skip_matches: usize,
    max_matches: Option<usize>,
    mut on_match: Option<MatchCallback<'_>>,
) -> Result<FindSummary, DocsightError> {
    if let Some(index) = &index {
        index.verify_document_sha256(&document.sha256)?;
        if let SearchIndexSource::Reader(reader) = index {
            reader.verify_checksum()?;
        }
    }
    if request.pattern.is_empty() {
        return Err(DocsightError::InvalidArgument {
            message: "find pattern must not be empty".to_owned(),
        });
    }
    if let (Some(region), None) = (request.region, request.pages) {
        return Err(DocsightError::InvalidArgument {
            message: format!(
                "a find region {region:?} requires a single page selected with --pages"
            ),
        });
    }
    if let (Some(_), Some((start, end))) = (request.region, request.pages)
        && start != end
    {
        return Err(DocsightError::InvalidArgument {
            message: "a find region applies to exactly one page".to_owned(),
        });
    }

    let matcher = build_matcher(request)?;
    let mut casefold_scratch = CaseFoldScratch::default();
    let mut text_scratch = String::new();
    let warning_index = FindWarningIndex::new(&document.warnings);
    let candidate_ids = match (&index, request.mode) {
        (Some(index), FindMode::Literal) => {
            index.candidate_indices_for_literal(&request.pattern)?
        }
        _ => None,
    };

    let mut total_matches = 0usize;
    let mut geometry_unavailable_matches = 0usize;
    let mut skipped_matches = 0usize;
    let mut searched_objects = 0usize;
    let mut candidate_cursor = 0usize;
    let mut seen_objects = 0usize;
    let mut stopped_early = false;

    let mut visit_object = |object: DocumentObject<'_>| -> Result<bool, DocsightError> {
        let doc_index = seen_objects;
        seen_objects += 1;
        if let Some(index) = &index {
            if doc_index >= index.entry_count() {
                return Err(DocsightError::VerificationFailed {
                    message: "search sidecar index object count mismatch".to_owned(),
                });
            }
            index.verify_object_id(doc_index, *object.id())?;
        }
        let kind = find_kind(&object);
        if !request.kinds.is_empty() && !request.kinds.contains(&kind) {
            return Ok(true);
        }
        if request.pages.is_some() && !object_matches_location(&object, request) {
            return Ok(true);
        }
        searched_objects += 1;
        if let Some(list) = candidate_ids.as_deref() {
            while list
                .get(candidate_cursor)
                .is_some_and(|&candidate| (candidate as usize) < doc_index)
            {
                candidate_cursor += 1;
            }
            if list.get(candidate_cursor).copied() != Some(doc_index as u32) {
                return Ok(true);
            }
        }
        let text = borrowed_object_text(&object, &mut text_scratch);
        let mut cursor = CharOffsetCursor::new(text);
        let mut diagnostics: Option<Vec<String>> = None;
        let finished =
            matcher.for_each_range(text, &mut casefold_scratch, |start_byte, end_byte| {
                if let Some(limit) = max_matches
                    && total_matches >= limit
                {
                    return Err(DocsightError::ResourceLimit {
                        resource: "find matches".to_owned(),
                        limit: limit as u64,
                    });
                }
                let start_char = cursor.advance_to(start_byte)?;
                let (page, bbox) = object.location_at_char(start_char);
                if request.pages.is_some() && !location_selected(request, page, bbox) {
                    return Ok(true);
                }
                total_matches += 1;
                if page.is_none() || bbox.is_none() {
                    geometry_unavailable_matches += 1;
                }
                let Some(callback) = on_match.as_deref_mut() else {
                    return Ok(true);
                };
                if skipped_matches < skip_matches {
                    skipped_matches += 1;
                    return Ok(true);
                }
                let end_char = cursor.advance_to(end_byte)?;
                let object_diags = diagnostics
                    .get_or_insert_with(|| object_diagnostics(&warning_index, &object))
                    .clone();
                callback(FindMatch {
                    object_id: *object.id(),
                    kind,
                    container_id: object.container().map(|container| container.id),
                    page,
                    bbox,
                    matched: TextMatch {
                        start_char,
                        end_char,
                        text: text[start_byte..end_byte].to_owned(),
                    },
                    context_before: tail_chars(&text[..start_byte], MATCH_CONTEXT_CHARS),
                    context_after: head_chars(&text[end_byte..], MATCH_CONTEXT_CHARS),
                    source: object.source().path.clone(),
                    confidence: object.confidence(),
                    diagnostics: object_diags,
                })
            })?;
        Ok(finished)
    };

    for block in &document.blocks {
        if !visit_block_objects(block, None, 0, &mut visit_object)? {
            stopped_early = true;
            break;
        }
    }
    if !stopped_early {
        'pages: for page in &document.pages {
            for overlay in &page.overlays {
                if !visit_object(DocumentObject::Overlay(overlay))? {
                    stopped_early = true;
                    break 'pages;
                }
            }
        }
    }
    if !stopped_early {
        for link in &document.links {
            if !visit_object(DocumentObject::Hyperlink(link))? {
                stopped_early = true;
                break;
            }
        }
    }
    if !stopped_early
        && let Some(index) = &index
        && seen_objects != index.entry_count()
    {
        return Err(DocsightError::VerificationFailed {
            message: "search sidecar index object count mismatch".to_owned(),
        });
    }

    Ok(FindSummary {
        pattern: request.pattern.clone(),
        mode: request.mode,
        ignore_case: request.ignore_case,
        total_matches,
        searched_objects,
        geometry_unavailable_matches,
    })
}

fn borrowed_object_text<'a>(object: &DocumentObject<'a>, scratch: &'a mut String) -> &'a str {
    match object {
        DocumentObject::TableCell { cell, .. } => cell.text.as_str(),
        DocumentObject::Overlay(overlay) => overlay.text.as_str(),
        DocumentObject::Hyperlink(link) => link.text.as_str(),
        DocumentObject::Block { block, .. } => match &block.content {
            BlockContent::Paragraph(value) => value.text.as_str(),
            BlockContent::Heading(value) => value.text.as_str(),
            BlockContent::ListItem(value) => value.text.as_str(),
            BlockContent::Figure(value) => value
                .caption
                .as_deref()
                .or(value.alt_text.as_deref())
                .unwrap_or(""),
            BlockContent::Shape(value) => value.label.as_deref().unwrap_or(""),
            BlockContent::Note(value) => value.text.as_str(),
            BlockContent::Unknown(value) => value.details.as_deref().unwrap_or(""),
            BlockContent::Table(_) => {
                scratch.clear();
                block.visit_text(|chunk| scratch.push_str(chunk));
                scratch.as_str()
            }
        },
    }
}

fn object_matches_location(object: &DocumentObject<'_>, request: &FindRequest) -> bool {
    match object {
        DocumentObject::TableCell { cell, .. } => {
            if location_selected(request, object.page(), cell.bbox) {
                return true;
            }
            cell.continuations.iter().any(|fragment| {
                location_selected(request, Some(fragment.page), Some(fragment.bbox))
            })
        }
        DocumentObject::Block { block, .. } => {
            if location_selected(request, block.page, block.bbox) {
                return true;
            }
            block.continuations.iter().any(|fragment| {
                location_selected(request, Some(fragment.page), Some(fragment.bbox))
            })
        }
        _ => location_selected(request, object.page(), object.bbox()),
    }
}

fn location_selected(request: &FindRequest, page: Option<u32>, bbox: Option<Rect>) -> bool {
    let Some((start, end)) = request.pages else {
        return true;
    };
    let Some(page) = page.filter(|page| *page >= start && *page <= end) else {
        return false;
    };
    match request.region {
        Some(region) => page == start && bbox.is_some_and(|bbox| bbox.intersects(region)),
        None => true,
    }
}

#[derive(Default)]
struct CaseFoldScratch {
    characters: Vec<(usize, char)>,
    folded: Vec<(char, usize)>,
    starts: Vec<usize>,
}

struct CharOffsetCursor<'a> {
    text: &'a str,
    byte_offset: usize,
    char_offset: usize,
}

impl<'a> CharOffsetCursor<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            byte_offset: 0,
            char_offset: 0,
        }
    }

    fn advance_to(&mut self, target_byte: usize) -> Result<usize, DocsightError> {
        if target_byte < self.byte_offset || target_byte > self.text.len() {
            return Err(DocsightError::MalformedDocument {
                message: "find match byte offset moved backwards or past text end".to_owned(),
            });
        }
        let slice = self
            .text
            .get(self.byte_offset..target_byte)
            .ok_or_else(|| DocsightError::MalformedDocument {
                message: "find match byte offset is not on a UTF-8 boundary".to_owned(),
            })?;
        self.char_offset = self
            .char_offset
            .checked_add(slice.chars().count())
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "find character offset".to_owned(),
                limit: usize::MAX as u64,
            })?;
        self.byte_offset = target_byte;
        Ok(self.char_offset)
    }
}

enum Matcher {
    LiteralSensitive(Box<memmem::Finder<'static>>),
    LiteralCaseFold(Vec<char>),
    Regex(Regex),
}

impl Matcher {
    fn for_each_range<F>(
        &self,
        text: &str,
        scratch: &mut CaseFoldScratch,
        mut on_range: F,
    ) -> Result<bool, DocsightError>
    where
        F: FnMut(usize, usize) -> Result<bool, DocsightError>,
    {
        match self {
            Self::Regex(regex) => {
                for found in regex.find_iter(text) {
                    if found.start() == found.end() {
                        continue;
                    }
                    if !on_range(found.start(), found.end())? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Self::LiteralSensitive(finder) => {
                let bytes = text.as_bytes();
                let needle_len = finder.needle().len();
                let mut offset = 0_usize;
                while let Some(relative) = finder.find(&bytes[offset..]) {
                    let start = offset + relative;
                    let end = start + needle_len;
                    if !on_range(start, end)? {
                        return Ok(false);
                    }
                    offset = end;
                }
                Ok(true)
            }
            Self::LiteralCaseFold(folded_needle) => {
                casefold_for_each_range(text, folded_needle, scratch, on_range)
            }
        }
    }
}

fn build_matcher(request: &FindRequest) -> Result<Matcher, DocsightError> {
    match request.mode {
        FindMode::Literal if !request.ignore_case => Ok(Matcher::LiteralSensitive(Box::new(
            memmem::Finder::new(request.pattern.as_bytes()).into_owned(),
        ))),
        FindMode::Literal => Ok(Matcher::LiteralCaseFold(
            request
                .pattern
                .chars()
                .flat_map(char::to_lowercase)
                .collect(),
        )),
        FindMode::Regex => RegexBuilder::new(&request.pattern)
            .case_insensitive(request.ignore_case)
            .nest_limit(MAX_FIND_REGEX_NEST_LIMIT)
            .size_limit(MAX_FIND_REGEX_BYTES)
            .dfa_size_limit(MAX_FIND_REGEX_BYTES)
            .build()
            .map(Matcher::Regex)
            .map_err(|error| DocsightError::InvalidArgument {
                message: format!("find pattern is not a valid regular expression: {error}"),
            }),
    }
}

fn casefold_for_each_range<F>(
    text: &str,
    folded_needle: &[char],
    scratch: &mut CaseFoldScratch,
    mut on_range: F,
) -> Result<bool, DocsightError>
where
    F: FnMut(usize, usize) -> Result<bool, DocsightError>,
{
    if folded_needle.is_empty() {
        return Ok(true);
    }
    scratch.characters.clear();
    scratch.folded.clear();
    scratch.starts.clear();
    scratch.characters.extend(text.char_indices());
    scratch.starts.resize(scratch.characters.len(), 0);
    for (source_index, (_, character)) in scratch.characters.iter().enumerate() {
        scratch.starts[source_index] = scratch.folded.len();
        scratch
            .folded
            .extend(character.to_lowercase().map(|value| (value, source_index)));
    }
    let mut index = 0_usize;
    while index < scratch.characters.len() {
        let start = scratch.starts[index];
        let Some(end) = start.checked_add(folded_needle.len()) else {
            break;
        };
        if end <= scratch.folded.len()
            && scratch.folded[start..end]
                .iter()
                .map(|(value, _)| *value)
                .eq(folded_needle.iter().copied())
        {
            let last_source = scratch.folded[end - 1].1;
            let source_end = last_source.saturating_add(1).min(scratch.characters.len());
            let start_byte = scratch.characters[index].0;
            let end_byte = scratch
                .characters
                .get(source_end)
                .map(|(offset, _)| *offset)
                .unwrap_or(text.len());
            if !on_range(start_byte, end_byte)? {
                return Ok(false);
            }
            index = source_end;
        } else {
            index += 1;
        }
    }
    Ok(true)
}

fn visit_block_objects<'a, F>(
    block: &'a Block,
    anchor: Option<&'a Block>,
    depth: usize,
    visit: &mut F,
) -> Result<bool, DocsightError>
where
    F: FnMut(DocumentObject<'a>) -> Result<bool, DocsightError>,
{
    if depth > MAX_FIND_NESTING {
        return Err(DocsightError::ResourceLimit {
            resource: "find nested object depth".to_owned(),
            limit: MAX_FIND_NESTING as u64,
        });
    }
    let BlockContent::Table(table) = &block.content else {
        return visit(DocumentObject::Block {
            block,
            container: anchor,
        });
    };
    let table_anchor = anchor.unwrap_or(block);
    for cell in &table.cells {
        if !visit_cell_objects(table_anchor, cell, depth, visit)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn visit_cell_objects<'a, F>(
    table: &'a Block,
    cell: &'a TableCell,
    depth: usize,
    visit: &mut F,
) -> Result<bool, DocsightError>
where
    F: FnMut(DocumentObject<'a>) -> Result<bool, DocsightError>,
{
    if cell.blocks.is_empty() {
        return visit(DocumentObject::TableCell { table, cell });
    }
    let has_nested_table = cell
        .blocks
        .iter()
        .any(|nested| matches!(nested.content, BlockContent::Table(_)));
    if !has_nested_table {
        return visit(DocumentObject::TableCell { table, cell });
    }
    for nested in &cell.blocks {
        if !visit_block_objects(nested, Some(table), depth + 1, visit)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn find_kind(object: &DocumentObject<'_>) -> FindObjectKind {
    use docsight_core::{BlockKind, OverlayKind};
    match object {
        DocumentObject::Block { block, .. } => match block.kind {
            BlockKind::Paragraph => FindObjectKind::Paragraph,
            BlockKind::Heading => FindObjectKind::Heading,
            BlockKind::ListItem => FindObjectKind::ListItem,
            BlockKind::Table => FindObjectKind::Table,
            BlockKind::Figure => FindObjectKind::Figure,
            BlockKind::Shape => FindObjectKind::Shape,
            BlockKind::Note => FindObjectKind::Note,
            BlockKind::Unknown => FindObjectKind::Unknown,
        },
        DocumentObject::TableCell { .. } => FindObjectKind::TableCell,
        DocumentObject::Overlay(overlay) => match overlay.kind {
            OverlayKind::Header => FindObjectKind::Header,
            OverlayKind::Footer => FindObjectKind::Footer,
            OverlayKind::Watermark => FindObjectKind::Watermark,
            OverlayKind::CommentMarker => FindObjectKind::CommentMarker,
            OverlayKind::Annotation => FindObjectKind::Annotation,
        },
        DocumentObject::Hyperlink(_) => FindObjectKind::Hyperlink,
    }
}

fn object_diagnostics(
    warning_index: &FindWarningIndex<'_>,
    object: &DocumentObject<'_>,
) -> Vec<String> {
    warning_index
        .codes(object)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

fn tail_chars(text: &str, count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    let start = text
        .char_indices()
        .rev()
        .nth(count - 1)
        .map_or(0, |(index, _)| index);
    text[start..].to_owned()
}

fn head_chars(text: &str, count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    let end = text
        .char_indices()
        .nth(count)
        .map_or(text.len(), |(index, _)| index);
    text[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use docsight_core::{
        BlockKind, CellFormat, DocumentFormat, DocumentMetadata, IrVersion, LayoutFlags,
        ParagraphBlock, ParagraphFormat, SourceSpan, TableBlock, TrackedChanges,
    };

    fn nested_table_document(levels: usize) -> Document {
        let mut current = Block {
            id: ObjectId::from_raw("p_leaf").unwrap_or(ObjectId::EMPTY),
            kind: BlockKind::Paragraph,
            page: None,
            bbox: None,
            z_index: 0,
            reading_order: 1,
            source: SourceSpan::new("leaf"),
            confidence: 1.0,
            flags: LayoutFlags::default(),
            format: ParagraphFormat::default(),
            continuations: Vec::new(),
            inline_runs: Vec::new(),
            content: BlockContent::Paragraph(ParagraphBlock {
                text: "quarterly target".to_owned(),
                style_id: None,
            }),
        };
        for level in 0..levels {
            let cell = TableCell {
                id: ObjectId::from_raw(format!("cell_{level}")).unwrap_or(ObjectId::EMPTY),
                row: 0,
                column: 0,
                row_span: 1,
                column_span: 1,
                bbox: None,
                page: None,
                continuations: Vec::new(),
                format: CellFormat::default(),
                text: "quarterly target".to_owned(),
                blocks: vec![current],
                source: SourceSpan::new(format!("cell_{level}")),
            };
            current = Block {
                id: ObjectId::from_raw(format!("tbl_{level}")).unwrap_or(ObjectId::EMPTY),
                kind: BlockKind::Table,
                page: None,
                bbox: None,
                z_index: 0,
                reading_order: 1,
                source: SourceSpan::new(format!("tbl_{level}")),
                confidence: 1.0,
                flags: LayoutFlags::default(),
                format: ParagraphFormat::default(),
                continuations: Vec::new(),
                inline_runs: Vec::new(),
                content: BlockContent::Table(TableBlock {
                    rows: 1,
                    columns: 1,
                    header_rows: 0,
                    cells: vec![cell],
                    column_widths_pt: None,
                    row_heights_pt: Vec::new(),
                    cant_split_rows: Vec::new(),
                    detector: None,
                }),
            };
        }
        Document {
            version: IrVersion::current(),
            id: "doc_test".to_owned(),
            sha256: "0".repeat(64),
            format: DocumentFormat::Docx,
            size_bytes: 0,
            metadata: DocumentMetadata::default(),
            styles: Vec::new(),
            sections: Vec::new(),
            pages: Vec::new(),
            blocks: vec![current],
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
        }
    }

    #[test]
    fn find_rejects_nesting_beyond_limit() {
        let request = FindRequest {
            pattern: "quarterly target".to_owned(),
            mode: FindMode::Literal,
            ignore_case: false,
            kinds: BTreeSet::new(),
            pages: None,
            region: None,
        };
        let within_limit = nested_table_document(MAX_FIND_NESTING + 1);
        assert!(matches!(find(&within_limit, &request), Ok(result) if result.total_matches == 1));

        let too_deep = nested_table_document(MAX_FIND_NESTING + 2);
        assert!(matches!(
            find(&too_deep, &request),
            Err(DocsightError::ResourceLimit { limit: 64, .. })
        ));
    }

    #[test]
    fn find_with_search_sidecar_matches_brute_force() -> Result<(), DocsightError> {
        let mut document = nested_table_document(2);
        document.pages.push(docsight_core::Page {
            number: 1,
            width_pt: 612.0,
            height_pt: 792.0,
            rotation: 0,
            user_unit: 1.0,
            section_index: None,
            block_ids: vec![document.blocks[0].id],
            continued_block_ids: Vec::new(),
            overlays: vec![docsight_core::Overlay {
                id: ObjectId::from_raw("ov_1")?,
                kind: docsight_core::OverlayKind::Header,
                page: 1,
                bbox: Some(Rect::new(10.0, 10.0, 200.0, 30.0)?),
                text: "Annual Revenue Summary".to_owned(),
                source: SourceSpan::new("hdr[1]"),
                subtype: None,
                author: None,
                subject: None,
                modified: None,
                in_reply_to: None,
                quad_points: Vec::new(),
                confidence: None,
            }],
        });
        document.blocks[0].page = Some(1);
        document.blocks[0].bbox = Some(Rect::new(10.0, 50.0, 300.0, 120.0)?);
        document.links.push(docsight_core::Hyperlink {
            id: ObjectId::from_raw("lnk_1")?,
            text: "Quarterly Portal".to_owned(),
            target: "https://example.invalid".to_owned(),
            is_external: true,
            page: Some(1),
            bbox: Some(Rect::new(10.0, 140.0, 150.0, 160.0)?),
            anchor_path: None,
            source: SourceSpan::new("lnk[1]"),
        });

        let raw = SearchSidecarIndex::build(&document)?.to_bytes()?;
        let index = SearchSidecarIndex::from_bytes(&raw)?;
        for (pattern, mode, ignore_case) in [
            ("quarterly", FindMode::Literal, false),
            ("QUARTERLY", FindMode::Literal, true),
            ("target", FindMode::Literal, false),
            ("qu", FindMode::Literal, true),
            ("absent_term", FindMode::Literal, false),
            ("Rev[a-z]+", FindMode::Regex, false),
        ] {
            let request = FindRequest {
                pattern: pattern.to_owned(),
                mode,
                ignore_case,
                kinds: BTreeSet::new(),
                pages: None,
                region: None,
            };
            assert_eq!(
                find_with_index(&document, &request, &index)?,
                find(&document, &request)?,
                "pattern={pattern} mode={mode:?} ignore_case={ignore_case}"
            );
        }

        let mut wrong = document.clone();
        wrong.sha256 = "f".repeat(64);
        let request = FindRequest {
            pattern: "target".to_owned(),
            mode: FindMode::Literal,
            ignore_case: false,
            kinds: BTreeSet::new(),
            pages: None,
            region: None,
        };
        assert!(find_with_index(&wrong, &request, &index).is_err());
        Ok(())
    }

    #[test]
    fn find_utf8_cursor_and_streaming_match_reference() -> Result<(), DocsightError> {
        let text = "café 😀 alpha\u{0130} café 😀 café 😀 café";
        let mut document = nested_table_document(0);
        document.blocks[0].page = Some(1);
        document.blocks[0].bbox = Some(Rect::new(10.0, 20.0, 300.0, 40.0)?);
        document.blocks[0].content = BlockContent::Paragraph(ParagraphBlock {
            text: text.to_owned(),
            style_id: None,
        });

        for (pattern, mode, ignore_case) in [
            ("café", FindMode::Literal, false),
            ("CAFÉ", FindMode::Literal, true),
            ("i\u{0307}", FindMode::Literal, true),
            ("😀", FindMode::Literal, false),
            ("café\\s+😀", FindMode::Regex, false),
        ] {
            let request = FindRequest {
                pattern: pattern.to_owned(),
                mode,
                ignore_case,
                kinds: BTreeSet::new(),
                pages: None,
                region: None,
            };
            let full = find(&document, &request)?;
            let summary = find_summary(&document, &request)?;
            assert_eq!(summary.total_matches, full.total_matches);
            assert_eq!(summary.searched_objects, full.searched_objects);
            assert_eq!(
                summary.geometry_unavailable_matches,
                full.geometry_unavailable_matches
            );

            for found in &full.matches {
                let expected_text: String = text
                    .chars()
                    .skip(found.matched.start_char)
                    .take(found.matched.end_char - found.matched.start_char)
                    .collect();
                assert_eq!(found.matched.text, expected_text);
            }

            let mut streamed = Vec::new();
            find_streaming(&document, &request, 1, |matched| {
                streamed.push(matched);
                Ok(streamed.len() < 2)
            })?;
            let expected: Vec<FindMatch> = full.matches.iter().skip(1).take(2).cloned().collect();
            assert_eq!(streamed, expected);
        }

        let too_nested = "(".repeat((MAX_FIND_REGEX_NEST_LIMIT as usize) + 4)
            + "a"
            + &")".repeat((MAX_FIND_REGEX_NEST_LIMIT as usize) + 4);
        let request = FindRequest {
            pattern: too_nested,
            mode: FindMode::Regex,
            ignore_case: false,
            kinds: BTreeSet::new(),
            pages: None,
            region: None,
        };
        assert!(matches!(
            find(&document, &request),
            Err(DocsightError::InvalidArgument { .. })
        ));
        Ok(())
    }

    #[test]
    fn streaming_find_honors_unbounded_default_and_explicit_match_cap() -> Result<(), DocsightError>
    {
        let mut document = nested_table_document(1);
        document.blocks[0].content = BlockContent::Paragraph(docsight_core::ParagraphBlock {
            text: "aa ".repeat(40),
            style_id: None,
        });
        let request = FindRequest {
            pattern: "aa".to_owned(),
            mode: FindMode::Literal,
            ignore_case: false,
            kinds: BTreeSet::new(),
            pages: None,
            region: None,
        };
        let mut seen = 0_usize;
        let summary = find_streaming(&document, &request, 0, |_| {
            seen += 1;
            Ok(true)
        })?;
        assert_eq!(summary.total_matches, 40);
        assert_eq!(seen, 40);
        assert!(matches!(
            find_with_limit(&document, &request, Some(10)),
            Err(DocsightError::ResourceLimit { resource, limit: 10 })
                if resource == "find matches"
        ));
        assert_eq!(
            find_with_limit(&document, &request, Some(40))?.total_matches,
            40
        );
        assert!(matches!(
            find_streaming_with_limit(&document, &request, 0, Some(39), |_| Ok(true)),
            Err(DocsightError::ResourceLimit { resource, limit: 39 })
                if resource == "find matches"
        ));
        let mut many_doc = nested_table_document(1);
        many_doc.blocks[0].content = BlockContent::Paragraph(docsight_core::ParagraphBlock {
            text: "x".repeat(MAX_FIND_MATCHES + 5),
            style_id: None,
        });
        let x_req = FindRequest {
            pattern: "x".to_owned(),
            mode: FindMode::Literal,
            ignore_case: false,
            kinds: BTreeSet::new(),
            pages: None,
            region: None,
        };
        assert_eq!(find(&many_doc, &x_req)?.total_matches, MAX_FIND_MATCHES + 5);
        assert!(matches!(
            find_with_limit(&many_doc, &x_req, Some(MAX_FIND_MATCHES)),
            Err(DocsightError::ResourceLimit { resource, limit })
                if resource == "find matches" && limit == MAX_FIND_MATCHES as u64
        ));
        let mut streamed_count = 0_usize;
        let streamed_summary = find_streaming(&many_doc, &x_req, 0, |_| {
            streamed_count += 1;
            Ok(true)
        })?;
        assert_eq!(streamed_summary.total_matches, MAX_FIND_MATCHES + 5);
        assert_eq!(streamed_count, MAX_FIND_MATCHES + 5);
        Ok(())
    }

    #[test]
    fn find_with_search_sidecar_reader_matches_in_memory_index() -> Result<(), DocsightError> {
        let mut document = nested_table_document(2);
        document.pages.push(docsight_core::Page {
            number: 1,
            width_pt: 612.0,
            height_pt: 792.0,
            rotation: 0,
            user_unit: 1.0,
            section_index: None,
            block_ids: vec![document.blocks[0].id],
            continued_block_ids: Vec::new(),
            overlays: vec![docsight_core::Overlay {
                id: ObjectId::from_raw("ov_r1")?,
                kind: docsight_core::OverlayKind::Header,
                page: 1,
                bbox: Some(Rect::new(10.0, 10.0, 200.0, 30.0)?),
                text: "Annual Revenue Summary".to_owned(),
                source: SourceSpan::new("hdr[1]"),
                subtype: None,
                author: None,
                subject: None,
                modified: None,
                in_reply_to: None,
                quad_points: Vec::new(),
                confidence: None,
            }],
        });
        document.blocks[0].page = Some(1);
        document.blocks[0].bbox = Some(Rect::new(10.0, 50.0, 300.0, 120.0)?);
        document.links.push(docsight_core::Hyperlink {
            id: ObjectId::from_raw("lnk_r1")?,
            text: "Quarterly Portal".to_owned(),
            target: "https://example.invalid".to_owned(),
            is_external: true,
            page: Some(1),
            bbox: Some(Rect::new(10.0, 140.0, 150.0, 160.0)?),
            anchor_path: None,
            source: SourceSpan::new("lnk[1]"),
        });

        let raw = SearchSidecarIndex::build(&document)?.to_bytes()?;
        let source: std::sync::Arc<dyn docsight_core::ByteSource> =
            std::sync::Arc::new(docsight_core::MemByteSource::from(raw.as_slice()));
        let reader = SearchSidecarReader::open(source)?;
        let index = SearchSidecarIndex::from_bytes(&raw)?;
        for (pattern, mode, ignore_case) in [
            ("quarterly", FindMode::Literal, false),
            ("QUARTERLY", FindMode::Literal, true),
            ("target", FindMode::Literal, false),
            ("qu", FindMode::Literal, true),
            ("absent_term", FindMode::Literal, false),
            ("Rev[a-z]+", FindMode::Regex, false),
        ] {
            let request = FindRequest {
                pattern: pattern.to_owned(),
                mode,
                ignore_case,
                kinds: BTreeSet::new(),
                pages: None,
                region: None,
            };
            assert_eq!(
                find_with_reader(&document, &request, &reader)?,
                find_with_index(&document, &request, &index)?,
                "pattern={pattern} mode={mode:?} ignore_case={ignore_case}"
            );
            let mut streamed = Vec::new();
            let summary = find_with_reader_streaming(&document, &request, &reader, 0, |m| {
                streamed.push(m);
                Ok(true)
            })?;
            assert_eq!(summary.total_matches, streamed.len());
            assert_eq!(
                streamed,
                find_with_index(&document, &request, &index)?.matches
            );
        }

        let mut tampered = raw;
        if let Some(last) = tampered.last_mut() {
            *last ^= 0x01;
        }
        let tampered_src: std::sync::Arc<dyn docsight_core::ByteSource> =
            std::sync::Arc::new(docsight_core::MemByteSource::from(tampered.as_slice()));
        let tampered_reader = SearchSidecarReader::open(tampered_src)?;
        let tampered_req = FindRequest {
            pattern: "absent_term".to_owned(),
            mode: FindMode::Literal,
            ignore_case: false,
            kinds: BTreeSet::new(),
            pages: None,
            region: None,
        };
        assert!(find_with_reader(&document, &tampered_req, &tampered_reader).is_err());
        Ok(())
    }
}
