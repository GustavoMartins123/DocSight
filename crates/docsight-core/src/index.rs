use crate::hash::FxHashMap;
use crate::{Block, BlockContent, DocsightError, Document, ObjectId, Rect};
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

pub const SEARCH_INDEX_MAGIC: [u8; 4] = *b"DSSI";
pub const SEARCH_INDEX_VERSION: u32 = 1;
pub const SPATIAL_INDEX_MAGIC: [u8; 4] = *b"DSRI";
pub const SPATIAL_INDEX_VERSION: u32 = 1;

const MAX_INDEX_NESTING: usize = 64;
const STR_NODE_CAPACITY: usize = 16;
const CHECKSUM_BYTES: usize = 32;
const HEADER_BYTES: usize = 4 + 4 + CHECKSUM_BYTES;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchIndexEntry {
    pub object_id: ObjectId,
    pub page_start: u32,
    pub page_end: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchSidecarIndex {
    document_sha256: [u8; 32],
    entries: Vec<SearchIndexEntry>,
    trigrams: Vec<([u32; 3], Vec<u32>)>,
    tokens: Vec<(String, Vec<u32>)>,
}

impl SearchSidecarIndex {
    pub fn build(document: &Document) -> Result<Self, DocsightError> {
        let document_sha256 = decode_sha256_hex(&document.sha256)?;
        let mut entries = Vec::new();
        let mut trigram_map: FxHashMap<[u32; 3], Vec<u32>> = FxHashMap::default();
        let mut token_map: FxHashMap<String, Vec<u32>> = FxHashMap::default();
        let mut folded = Vec::new();
        let mut token = String::new();

        for block in &document.blocks {
            collect_block_for_search(
                block,
                None,
                0,
                &mut entries,
                &mut trigram_map,
                &mut token_map,
                &mut folded,
                &mut token,
            )?;
        }
        for page in &document.pages {
            for overlay in &page.overlays {
                index_search_object(
                    overlay.id,
                    overlay.page,
                    overlay.page,
                    &overlay.text,
                    &mut entries,
                    &mut trigram_map,
                    &mut token_map,
                    &mut folded,
                    &mut token,
                )?;
            }
        }
        for link in &document.links {
            let page = link.page.unwrap_or(0);
            index_search_object(
                link.id,
                page,
                page,
                &link.text,
                &mut entries,
                &mut trigram_map,
                &mut token_map,
                &mut folded,
                &mut token,
            )?;
        }

        let mut trigrams: Vec<([u32; 3], Vec<u32>)> = trigram_map.into_iter().collect();
        trigrams.sort_unstable_by_key(|left| left.0);
        let mut tokens: Vec<(String, Vec<u32>)> = token_map.into_iter().collect();
        tokens.sort_unstable_by(|left, right| left.0.cmp(&right.0));

        Ok(Self {
            document_sha256,
            entries,
            trigrams,
            tokens,
        })
    }

    pub fn document_sha256(&self) -> &[u8; 32] {
        &self.document_sha256
    }

    pub fn verify_document_sha256(&self, expected_hex: &str) -> Result<(), DocsightError> {
        let expected = decode_sha256_hex(expected_hex)?;
        if self.document_sha256 != expected {
            return Err(DocsightError::VerificationFailed {
                message: "search sidecar index document digest mismatch".to_owned(),
            });
        }
        Ok(())
    }

    pub fn entries(&self) -> &[SearchIndexEntry] {
        &self.entries
    }

    pub fn trigrams(&self) -> &[([u32; 3], Vec<u32>)] {
        &self.trigrams
    }

    pub fn tokens(&self) -> &[(String, Vec<u32>)] {
        &self.tokens
    }

    pub fn query_token(&self, token: &str) -> Vec<u32> {
        let folded: String = token.chars().flat_map(char::to_lowercase).collect();
        self.tokens
            .binary_search_by(|(candidate, _)| candidate.as_str().cmp(folded.as_str()))
            .map(|index| self.tokens[index].1.clone())
            .unwrap_or_default()
    }

    pub fn candidate_indices_for_literal(&self, needle: &str) -> Option<Vec<u32>> {
        let folded: Vec<u32> = needle
            .chars()
            .flat_map(char::to_lowercase)
            .map(u32::from)
            .collect();
        if folded.len() < 3 {
            return None;
        }
        let mut keys: Vec<[u32; 3]> = folded
            .windows(3)
            .map(|window| [window[0], window[1], window[2]])
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let mut postings: Vec<&[u32]> = Vec::with_capacity(keys.len());
        for key in keys {
            match self
                .trigrams
                .binary_search_by(|(candidate, _)| candidate.cmp(&key))
            {
                Ok(index) => postings.push(&self.trigrams[index].1),
                Err(_) => return Some(Vec::new()),
            }
        }
        postings.sort_unstable_by_key(|list| list.len());
        let mut current = postings[0].to_vec();
        let mut scratch = Vec::new();
        for next in &postings[1..] {
            intersect_sorted(&current, next, &mut scratch);
            std::mem::swap(&mut current, &mut scratch);
            if current.is_empty() {
                break;
            }
        }
        Some(current)
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, DocsightError> {
        let mut out = Vec::new();
        out.extend_from_slice(&SEARCH_INDEX_MAGIC);
        out.extend_from_slice(&SEARCH_INDEX_VERSION.to_be_bytes());
        out.extend_from_slice(&self.document_sha256);

        write_u32(&mut out, self.entries.len(), "search index entries")?;
        for entry in &self.entries {
            let id_bytes = entry.object_id.as_str().as_bytes();
            let id_len = u8::try_from(id_bytes.len()).map_err(|_| invalid_index("object id"))?;
            out.push(id_len);
            out.extend_from_slice(id_bytes);
            out.extend_from_slice(&entry.page_start.to_be_bytes());
            out.extend_from_slice(&entry.page_end.to_be_bytes());
        }

        write_u32(&mut out, self.trigrams.len(), "search index trigrams")?;
        for (trigram, postings) in &self.trigrams {
            for scalar in trigram {
                out.extend_from_slice(&scalar.to_be_bytes());
            }
            write_postings(&mut out, postings)?;
        }

        write_u32(&mut out, self.tokens.len(), "search index tokens")?;
        for (token, postings) in &self.tokens {
            write_u32(&mut out, token.len(), "search index token bytes")?;
            out.extend_from_slice(token.as_bytes());
            write_postings(&mut out, postings)?;
        }

        let checksum = Sha256::digest(&out);
        out.extend_from_slice(&checksum);
        Ok(out)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DocsightError> {
        let body = verify_framed_bytes(bytes, &SEARCH_INDEX_MAGIC, SEARCH_INDEX_VERSION)?;
        let mut reader = BinReader::new(&body[HEADER_BYTES..]);
        let mut document_sha256 = [0_u8; 32];
        document_sha256.copy_from_slice(&body[8..HEADER_BYTES]);

        let entry_count = reader.read_u32()? as usize;
        let mut entries = Vec::with_capacity(entry_count.min(1024));
        for _ in 0..entry_count {
            let id_len = usize::from(reader.read_u8()?);
            let id_bytes = reader.read_bytes(id_len)?;
            let id_text = std::str::from_utf8(id_bytes)
                .map_err(|_| invalid_index("search index object id is not UTF-8"))?;
            let object_id = ObjectId::from_raw(id_text)
                .map_err(|_| invalid_index("search index object id is invalid"))?;
            let page_start = reader.read_u32()?;
            let page_end = reader.read_u32()?;
            if page_end < page_start {
                return Err(invalid_index("search index page range is inverted"));
            }
            entries.push(SearchIndexEntry {
                object_id,
                page_start,
                page_end,
            });
        }

        let entry_limit =
            u32::try_from(entries.len()).map_err(|_| invalid_index("entry count overflow"))?;

        let trigram_count = reader.read_u32()? as usize;
        let mut trigrams = Vec::with_capacity(trigram_count.min(1024));
        let mut prev_trigram: Option<[u32; 3]> = None;
        for _ in 0..trigram_count {
            let a = reader.read_u32()?;
            let b = reader.read_u32()?;
            let c = reader.read_u32()?;
            if char::from_u32(a).is_none()
                || char::from_u32(b).is_none()
                || char::from_u32(c).is_none()
            {
                return Err(invalid_index(
                    "search index trigram contains invalid scalar",
                ));
            }
            let key = [a, b, c];
            if prev_trigram.is_some_and(|prev| key <= prev) {
                return Err(invalid_index(
                    "search index trigrams are not strictly sorted",
                ));
            }
            prev_trigram = Some(key);
            let postings = read_postings(&mut reader, entry_limit)?;
            trigrams.push((key, postings));
        }

        let token_count = reader.read_u32()? as usize;
        let mut tokens = Vec::with_capacity(token_count.min(1024));
        let mut prev_token: Option<String> = None;
        for _ in 0..token_count {
            let token_len = reader.read_u32()? as usize;
            let token_bytes = reader.read_bytes(token_len)?;
            let token = std::str::from_utf8(token_bytes)
                .map_err(|_| invalid_index("search index token is not UTF-8"))?
                .to_owned();
            if token.is_empty() {
                return Err(invalid_index("search index contains empty token"));
            }
            if prev_token
                .as_deref()
                .is_some_and(|prev| token.as_str() <= prev)
            {
                return Err(invalid_index("search index tokens are not strictly sorted"));
            }
            prev_token = Some(token.clone());
            let postings = read_postings(&mut reader, entry_limit)?;
            tokens.push((token, postings));
        }

        reader.finish()?;
        Ok(Self {
            document_sha256,
            entries,
            trigrams,
            tokens,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_block_for_search(
    block: &Block,
    anchor_page: Option<u32>,
    depth: usize,
    entries: &mut Vec<SearchIndexEntry>,
    trigram_map: &mut FxHashMap<[u32; 3], Vec<u32>>,
    token_map: &mut FxHashMap<String, Vec<u32>>,
    folded: &mut Vec<char>,
    token: &mut String,
) -> Result<(), DocsightError> {
    if depth > MAX_INDEX_NESTING {
        return Err(DocsightError::ResourceLimit {
            resource: "search index nested object depth".to_owned(),
            limit: MAX_INDEX_NESTING as u64,
        });
    }
    let BlockContent::Table(table) = &block.content else {
        let (page_start, page_end) =
            fragment_page_range(block.page.or(anchor_page), &block.continuations);
        let text = block.text();
        return index_search_object(
            block.id,
            page_start,
            page_end,
            &text,
            entries,
            trigram_map,
            token_map,
            folded,
            token,
        );
    };
    let table_page = anchor_page.or(block.page);
    for cell in &table.cells {
        let has_nested_table = cell
            .blocks
            .iter()
            .any(|nested| matches!(nested.content, BlockContent::Table(_)));
        if cell.blocks.is_empty() || !has_nested_table {
            let (page_start, page_end) =
                fragment_page_range(cell.page.or(table_page), &cell.continuations);
            index_search_object(
                cell.id,
                page_start,
                page_end,
                &cell.text,
                entries,
                trigram_map,
                token_map,
                folded,
                token,
            )?;
        } else {
            for nested in &cell.blocks {
                collect_block_for_search(
                    nested,
                    table_page,
                    depth + 1,
                    entries,
                    trigram_map,
                    token_map,
                    folded,
                    token,
                )?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn index_search_object(
    object_id: ObjectId,
    page_start: u32,
    page_end: u32,
    text: &str,
    entries: &mut Vec<SearchIndexEntry>,
    trigram_map: &mut FxHashMap<[u32; 3], Vec<u32>>,
    token_map: &mut FxHashMap<String, Vec<u32>>,
    folded: &mut Vec<char>,
    token: &mut String,
) -> Result<(), DocsightError> {
    let doc_index = u32::try_from(entries.len()).map_err(|_| DocsightError::ResourceLimit {
        resource: "search index objects".to_owned(),
        limit: u64::from(u32::MAX),
    })?;
    entries.push(SearchIndexEntry {
        object_id,
        page_start,
        page_end,
    });
    folded.clear();
    folded.extend(text.chars().flat_map(char::to_lowercase));
    for window in folded.windows(3) {
        let key = [
            u32::from(window[0]),
            u32::from(window[1]),
            u32::from(window[2]),
        ];
        let list = trigram_map.entry(key).or_default();
        if list.last() != Some(&doc_index) {
            list.push(doc_index);
        }
    }
    token.clear();
    for &ch in folded.iter() {
        if ch.is_alphanumeric() {
            token.push(ch);
        } else if !token.is_empty() {
            push_token_posting(token_map, token, doc_index);
            token.clear();
        }
    }
    if !token.is_empty() {
        push_token_posting(token_map, token, doc_index);
        token.clear();
    }
    Ok(())
}

fn push_token_posting(token_map: &mut FxHashMap<String, Vec<u32>>, token: &str, doc_index: u32) {
    if let Some(list) = token_map.get_mut(token) {
        if list.last() != Some(&doc_index) {
            list.push(doc_index);
        }
    } else {
        token_map.insert(token.to_owned(), vec![doc_index]);
    }
}

fn fragment_page_range(
    primary: Option<u32>,
    continuations: &[crate::BlockContinuation],
) -> (u32, u32) {
    let mut min_page = primary.unwrap_or(0);
    let mut max_page = min_page;
    for fragment in continuations {
        if min_page == 0 || fragment.page < min_page {
            min_page = fragment.page;
        }
        if fragment.page > max_page {
            max_page = fragment.page;
        }
    }
    (min_page, max_page)
}

fn intersect_sorted(left: &[u32], right: &[u32], out: &mut Vec<u32>) {
    out.clear();
    let mut i = 0;
    let mut j = 0;
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(left[i]);
                i += 1;
                j += 1;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[repr(u8)]
pub enum SpatialEntryKind {
    Block = 0,
    Overlay = 1,
    Hyperlink = 2,
}

impl SpatialEntryKind {
    fn from_byte(byte: u8) -> Result<Self, DocsightError> {
        match byte {
            0 => Ok(Self::Block),
            1 => Ok(Self::Overlay),
            2 => Ok(Self::Hyperlink),
            _ => Err(invalid_index("spatial entry kind is invalid")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpatialEntry {
    pub kind: SpatialEntryKind,
    pub object_id: ObjectId,
    pub source_index: u32,
    pub bbox: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum RTreeChildren {
    Leaf { start: u32, len: u16 },
    Internal { start: u32, len: u16 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct RTreeNode {
    bbox: Rect,
    children: RTreeChildren,
}

#[derive(Clone, Debug, PartialEq)]
struct PageSpatialIndex {
    page: u32,
    entries: Vec<SpatialEntry>,
    nodes: Vec<RTreeNode>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpatialSidecarIndex {
    document_sha256: [u8; 32],
    pages: Vec<PageSpatialIndex>,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct NearestCandidate {
    distance_bits: u64,
    is_leaf: bool,
    index: usize,
}

impl SpatialSidecarIndex {
    pub fn build(document: &Document) -> Result<Self, DocsightError> {
        let document_sha256 = decode_sha256_hex(&document.sha256)?;
        let mut by_page: BTreeMap<u32, Vec<SpatialEntry>> = BTreeMap::new();

        for (index, block) in document.blocks.iter().enumerate() {
            let source_index = u32::try_from(index).map_err(|_| DocsightError::ResourceLimit {
                resource: "spatial index blocks".to_owned(),
                limit: u64::from(u32::MAX),
            })?;
            for (page, bbox) in block.fragments() {
                if is_valid_bbox(bbox) {
                    by_page.entry(page).or_default().push(SpatialEntry {
                        kind: SpatialEntryKind::Block,
                        object_id: block.id,
                        source_index,
                        bbox,
                    });
                }
            }
        }
        for page in &document.pages {
            for (index, overlay) in page.overlays.iter().enumerate() {
                let Some(bbox) = overlay.bbox else {
                    continue;
                };
                if is_valid_bbox(bbox) {
                    let source_index =
                        u32::try_from(index).map_err(|_| DocsightError::ResourceLimit {
                            resource: "spatial index overlays".to_owned(),
                            limit: u64::from(u32::MAX),
                        })?;
                    by_page.entry(overlay.page).or_default().push(SpatialEntry {
                        kind: SpatialEntryKind::Overlay,
                        object_id: overlay.id,
                        source_index,
                        bbox,
                    });
                }
            }
        }
        for (index, link) in document.links.iter().enumerate() {
            let (Some(page), Some(bbox)) = (link.page, link.bbox) else {
                continue;
            };
            if is_valid_bbox(bbox) {
                let source_index =
                    u32::try_from(index).map_err(|_| DocsightError::ResourceLimit {
                        resource: "spatial index links".to_owned(),
                        limit: u64::from(u32::MAX),
                    })?;
                by_page.entry(page).or_default().push(SpatialEntry {
                    kind: SpatialEntryKind::Hyperlink,
                    object_id: link.id,
                    source_index,
                    bbox,
                });
            }
        }

        let mut pages = Vec::with_capacity(by_page.len());
        for (page, raw_entries) in by_page {
            if raw_entries.is_empty() {
                continue;
            }
            let (entries, nodes) = pack_str_rtree(raw_entries)?;
            pages.push(PageSpatialIndex {
                page,
                entries,
                nodes,
            });
        }
        Ok(Self {
            document_sha256,
            pages,
        })
    }

    pub fn document_sha256(&self) -> &[u8; 32] {
        &self.document_sha256
    }

    pub fn verify_document_sha256(&self, expected_hex: &str) -> Result<(), DocsightError> {
        let expected = decode_sha256_hex(expected_hex)?;
        if self.document_sha256 != expected {
            return Err(DocsightError::VerificationFailed {
                message: "spatial sidecar index document digest mismatch".to_owned(),
            });
        }
        Ok(())
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub fn page_bounds(&self, page: u32) -> Option<Rect> {
        let index = self.page_index(page)?;
        index.nodes.last().map(|node| node.bbox)
    }

    pub fn query_point(&self, page: u32, x: f32, y: f32) -> Vec<&SpatialEntry> {
        let Some(index) = self.page_index(page) else {
            return Vec::new();
        };
        if !x.is_finite() || !y.is_finite() || index.nodes.is_empty() {
            return Vec::new();
        }
        let mut results = Vec::new();
        let mut stack = vec![index.nodes.len() - 1];
        while let Some(node_idx) = stack.pop() {
            let node = index.nodes[node_idx];
            if !node.bbox.contains_point(x, y) {
                continue;
            }
            match node.children {
                RTreeChildren::Leaf { start, len } => {
                    let start = start as usize;
                    let end = start + usize::from(len);
                    for entry in &index.entries[start..end] {
                        if entry.bbox.contains_point(x, y) {
                            results.push(entry);
                        }
                    }
                }
                RTreeChildren::Internal { start, len } => {
                    let start = start as usize;
                    let end = start + usize::from(len);
                    for child in start..end {
                        stack.push(child);
                    }
                }
            }
        }
        sort_spatial_results(&mut results);
        results
    }

    pub fn query_rect(&self, page: u32, rect: Rect) -> Vec<&SpatialEntry> {
        let Some(index) = self.page_index(page) else {
            return Vec::new();
        };
        if !is_valid_bbox(rect) || index.nodes.is_empty() {
            return Vec::new();
        }
        let mut results = Vec::new();
        let mut stack = vec![index.nodes.len() - 1];
        while let Some(node_idx) = stack.pop() {
            let node = index.nodes[node_idx];
            if !node.bbox.intersects(rect) {
                continue;
            }
            match node.children {
                RTreeChildren::Leaf { start, len } => {
                    let start = start as usize;
                    let end = start + usize::from(len);
                    for entry in &index.entries[start..end] {
                        if entry.bbox.intersects(rect) {
                            results.push(entry);
                        }
                    }
                }
                RTreeChildren::Internal { start, len } => {
                    let start = start as usize;
                    let end = start + usize::from(len);
                    for child in start..end {
                        stack.push(child);
                    }
                }
            }
        }
        sort_spatial_results(&mut results);
        results
    }

    pub fn query_rect_inclusive(&self, page: u32, rect: Rect) -> Vec<&SpatialEntry> {
        let Some(index) = self.page_index(page) else {
            return Vec::new();
        };
        if !is_valid_bbox(rect) || index.nodes.is_empty() {
            return Vec::new();
        }
        let mut results = Vec::new();
        let mut stack = vec![index.nodes.len() - 1];
        while let Some(node_idx) = stack.pop() {
            let node = index.nodes[node_idx];
            if !rects_touch_or_overlap(node.bbox, rect) {
                continue;
            }
            match node.children {
                RTreeChildren::Leaf { start, len } => {
                    let start = start as usize;
                    let end = start + usize::from(len);
                    for entry in &index.entries[start..end] {
                        if rects_touch_or_overlap(entry.bbox, rect) {
                            results.push(entry);
                        }
                    }
                }
                RTreeChildren::Internal { start, len } => {
                    let start = start as usize;
                    let end = start + usize::from(len);
                    for child in start..end {
                        stack.push(child);
                    }
                }
            }
        }
        sort_spatial_results(&mut results);
        results
    }

    pub fn nearest(&self, page: u32, rect: Rect) -> Vec<&SpatialEntry> {
        self.nearest_where(page, rect, |_| true)
    }

    pub fn nearest_where(
        &self,
        page: u32,
        rect: Rect,
        predicate: impl Fn(&SpatialEntry) -> bool,
    ) -> Vec<&SpatialEntry> {
        let Some(index) = self.page_index(page) else {
            return Vec::new();
        };
        if !is_valid_bbox(rect) || index.nodes.is_empty() {
            return Vec::new();
        }
        let root_idx = index.nodes.len() - 1;
        let mut heap = BinaryHeap::new();
        heap.push(Reverse(NearestCandidate {
            distance_bits: distance_bits(index.nodes[root_idx].bbox, rect),
            is_leaf: false,
            index: root_idx,
        }));
        let mut best_bits: Option<u64> = None;
        let mut results: Vec<&SpatialEntry> = Vec::new();

        while let Some(Reverse(item)) = heap.pop() {
            if best_bits.is_some_and(|best| item.distance_bits > best) {
                break;
            }
            if item.is_leaf {
                let entry = &index.entries[item.index];
                if predicate(entry) {
                    match best_bits {
                        None => {
                            best_bits = Some(item.distance_bits);
                            results.push(entry);
                        }
                        Some(best) if item.distance_bits < best => {
                            best_bits = Some(item.distance_bits);
                            results.clear();
                            results.push(entry);
                        }
                        Some(_) => results.push(entry),
                    }
                }
                continue;
            }
            let node = index.nodes[item.index];
            match node.children {
                RTreeChildren::Leaf { start, len } => {
                    let start = start as usize;
                    let end = start + usize::from(len);
                    for entry_idx in start..end {
                        let entry = &index.entries[entry_idx];
                        let dist = distance_bits(entry.bbox, rect);
                        if best_bits.is_none_or(|best| dist <= best) {
                            heap.push(Reverse(NearestCandidate {
                                distance_bits: dist,
                                is_leaf: true,
                                index: entry_idx,
                            }));
                        }
                    }
                }
                RTreeChildren::Internal { start, len } => {
                    let start = start as usize;
                    let end = start + usize::from(len);
                    for child_idx in start..end {
                        let dist = distance_bits(index.nodes[child_idx].bbox, rect);
                        if best_bits.is_none_or(|best| dist <= best) {
                            heap.push(Reverse(NearestCandidate {
                                distance_bits: dist,
                                is_leaf: false,
                                index: child_idx,
                            }));
                        }
                    }
                }
            }
        }
        sort_spatial_results(&mut results);
        results
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, DocsightError> {
        let mut out = Vec::new();
        out.extend_from_slice(&SPATIAL_INDEX_MAGIC);
        out.extend_from_slice(&SPATIAL_INDEX_VERSION.to_be_bytes());
        out.extend_from_slice(&self.document_sha256);

        write_u32(&mut out, self.pages.len(), "spatial index pages")?;
        for page in &self.pages {
            out.extend_from_slice(&page.page.to_be_bytes());
            write_u32(&mut out, page.entries.len(), "spatial index entries")?;
            for entry in &page.entries {
                out.push(entry.kind as u8);
                let id_bytes = entry.object_id.as_str().as_bytes();
                let id_len =
                    u8::try_from(id_bytes.len()).map_err(|_| invalid_index("object id"))?;
                out.push(id_len);
                out.extend_from_slice(id_bytes);
                out.extend_from_slice(&entry.source_index.to_be_bytes());
                write_rect(&mut out, entry.bbox);
            }
            write_u32(&mut out, page.nodes.len(), "spatial index nodes")?;
            for node in &page.nodes {
                write_rect(&mut out, node.bbox);
                match node.children {
                    RTreeChildren::Leaf { start, len } => {
                        out.push(0);
                        out.extend_from_slice(&start.to_be_bytes());
                        out.extend_from_slice(&len.to_be_bytes());
                    }
                    RTreeChildren::Internal { start, len } => {
                        out.push(1);
                        out.extend_from_slice(&start.to_be_bytes());
                        out.extend_from_slice(&len.to_be_bytes());
                    }
                }
            }
        }

        let checksum = Sha256::digest(&out);
        out.extend_from_slice(&checksum);
        Ok(out)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DocsightError> {
        let body = verify_framed_bytes(bytes, &SPATIAL_INDEX_MAGIC, SPATIAL_INDEX_VERSION)?;
        let mut reader = BinReader::new(&body[HEADER_BYTES..]);
        let mut document_sha256 = [0_u8; 32];
        document_sha256.copy_from_slice(&body[8..HEADER_BYTES]);

        let page_count = reader.read_u32()? as usize;
        let mut pages = Vec::with_capacity(page_count.min(256));
        let mut prev_page: Option<u32> = None;
        for _ in 0..page_count {
            let page = reader.read_u32()?;
            if prev_page.is_some_and(|prev| page <= prev) {
                return Err(invalid_index("spatial index pages are not strictly sorted"));
            }
            prev_page = Some(page);

            let entry_count = reader.read_u32()? as usize;
            let mut entries = Vec::with_capacity(entry_count.min(1024));
            for _ in 0..entry_count {
                let kind = SpatialEntryKind::from_byte(reader.read_u8()?)?;
                let id_len = usize::from(reader.read_u8()?);
                let id_bytes = reader.read_bytes(id_len)?;
                let id_text = std::str::from_utf8(id_bytes)
                    .map_err(|_| invalid_index("spatial entry object id is not UTF-8"))?;
                let object_id = ObjectId::from_raw(id_text)
                    .map_err(|_| invalid_index("spatial entry object id is invalid"))?;
                let source_index = reader.read_u32()?;
                let bbox = read_rect(&mut reader)?;
                entries.push(SpatialEntry {
                    kind,
                    object_id,
                    source_index,
                    bbox,
                });
            }

            let node_count = reader.read_u32()? as usize;
            if entry_count == 0 && node_count != 0 {
                return Err(invalid_index("empty spatial page has nodes"));
            }
            if entry_count > 0 && node_count == 0 {
                return Err(invalid_index("non-empty spatial page has no nodes"));
            }
            let mut nodes = Vec::with_capacity(node_count.min(1024));
            for node_idx in 0..node_count {
                let bbox = read_rect(&mut reader)?;
                let tag = reader.read_u8()?;
                let start = reader.read_u32()? as usize;
                let len = usize::from(reader.read_u16()?);
                if len == 0 {
                    return Err(invalid_index("spatial tree node has zero children"));
                }
                let end = start
                    .checked_add(len)
                    .ok_or_else(|| invalid_index("spatial node range overflow"))?;
                let children = match tag {
                    0 => {
                        if end > entries.len() {
                            return Err(invalid_index("spatial leaf exceeds entries"));
                        }
                        RTreeChildren::Leaf {
                            start: start as u32,
                            len: len as u16,
                        }
                    }
                    1 => {
                        if end > node_idx {
                            return Err(invalid_index("spatial internal node child out of order"));
                        }
                        RTreeChildren::Internal {
                            start: start as u32,
                            len: len as u16,
                        }
                    }
                    _ => return Err(invalid_index("spatial node tag is invalid")),
                };
                nodes.push(RTreeNode { bbox, children });
            }
            pages.push(PageSpatialIndex {
                page,
                entries,
                nodes,
            });
        }

        reader.finish()?;
        Ok(Self {
            document_sha256,
            pages,
        })
    }

    fn page_index(&self, page: u32) -> Option<&PageSpatialIndex> {
        self.pages
            .binary_search_by_key(&page, |entry| entry.page)
            .ok()
            .map(|index| &self.pages[index])
    }
}

fn pack_str_rtree(
    mut entries: Vec<SpatialEntry>,
) -> Result<(Vec<SpatialEntry>, Vec<RTreeNode>), DocsightError> {
    sort_by_center_x(&mut entries);
    let leaf_count = entries.len().div_ceil(STR_NODE_CAPACITY);
    let slice_count = (leaf_count as f64).sqrt().ceil().max(1.0) as usize;
    let slice_size = slice_count
        .saturating_mul(STR_NODE_CAPACITY)
        .max(STR_NODE_CAPACITY);
    for slice in entries.chunks_mut(slice_size) {
        sort_by_center_y(slice);
    }

    let mut nodes = Vec::new();
    let mut current_level: Vec<(usize, Rect)> = Vec::with_capacity(leaf_count);
    let mut start = 0_usize;
    while start < entries.len() {
        let len = (entries.len() - start).min(STR_NODE_CAPACITY);
        let bbox = union_rects(entries[start..start + len].iter().map(|entry| entry.bbox))?;
        let node_idx = nodes.len();
        nodes.push(RTreeNode {
            bbox,
            children: RTreeChildren::Leaf {
                start: u32::try_from(start).map_err(|_| invalid_index("leaf start overflow"))?,
                len: u16::try_from(len).map_err(|_| invalid_index("leaf len overflow"))?,
            },
        });
        current_level.push((node_idx, bbox));
        start += len;
    }

    let mut ordered_nodes = nodes;
    let mut level_nodes: Vec<RTreeNode> = current_level
        .iter()
        .map(|(idx, _)| ordered_nodes[*idx])
        .collect();
    if level_nodes.len() <= 1 {
        return Ok((entries, level_nodes));
    }

    let mut packed_nodes = Vec::with_capacity(level_nodes.len() * 2);
    let mut level_start = 0_usize;
    loop {
        let level_count = level_nodes.len();
        let node_leaf_count = level_count.div_ceil(STR_NODE_CAPACITY);
        let node_slice_count = (node_leaf_count as f64).sqrt().ceil().max(1.0) as usize;
        let node_slice_size = node_slice_count
            .saturating_mul(STR_NODE_CAPACITY)
            .max(STR_NODE_CAPACITY);
        level_nodes.sort_by(|left, right| {
            center_x(left.bbox)
                .total_cmp(&center_x(right.bbox))
                .then_with(|| center_y(left.bbox).total_cmp(&center_y(right.bbox)))
                .then_with(|| rect_cmp(left.bbox, right.bbox))
        });
        for slice in level_nodes.chunks_mut(node_slice_size) {
            slice.sort_by(|left, right| {
                center_y(left.bbox)
                    .total_cmp(&center_y(right.bbox))
                    .then_with(|| center_x(left.bbox).total_cmp(&center_x(right.bbox)))
                    .then_with(|| rect_cmp(left.bbox, right.bbox))
            });
        }
        packed_nodes.extend_from_slice(&level_nodes);
        if level_count == 1 {
            break;
        }
        let mut next_level = Vec::with_capacity(node_leaf_count);
        let mut offset = 0_usize;
        while offset < level_count {
            let len = (level_count - offset).min(STR_NODE_CAPACITY);
            let child_start = level_start + offset;
            let bbox = union_rects(
                packed_nodes[child_start..child_start + len]
                    .iter()
                    .map(|node| node.bbox),
            )?;
            next_level.push(RTreeNode {
                bbox,
                children: RTreeChildren::Internal {
                    start: u32::try_from(child_start)
                        .map_err(|_| invalid_index("node start overflow"))?,
                    len: u16::try_from(len).map_err(|_| invalid_index("node len overflow"))?,
                },
            });
            offset += len;
        }
        level_start = packed_nodes.len();
        level_nodes = next_level;
    }

    ordered_nodes.clear();
    Ok((entries, packed_nodes))
}

fn sort_by_center_x(entries: &mut [SpatialEntry]) {
    entries.sort_by(|left, right| {
        center_x(left.bbox)
            .total_cmp(&center_x(right.bbox))
            .then_with(|| center_y(left.bbox).total_cmp(&center_y(right.bbox)))
            .then_with(|| left.kind.cmp(&right.kind))
            .then_with(|| left.source_index.cmp(&right.source_index))
            .then_with(|| left.object_id.cmp(&right.object_id))
            .then_with(|| rect_cmp(left.bbox, right.bbox))
    });
}

fn sort_by_center_y(entries: &mut [SpatialEntry]) {
    entries.sort_by(|left, right| {
        center_y(left.bbox)
            .total_cmp(&center_y(right.bbox))
            .then_with(|| center_x(left.bbox).total_cmp(&center_x(right.bbox)))
            .then_with(|| left.kind.cmp(&right.kind))
            .then_with(|| left.source_index.cmp(&right.source_index))
            .then_with(|| left.object_id.cmp(&right.object_id))
            .then_with(|| rect_cmp(left.bbox, right.bbox))
    });
}

fn sort_spatial_results(results: &mut [&SpatialEntry]) {
    results.sort_by(|left, right| {
        left.kind
            .cmp(&right.kind)
            .then_with(|| left.source_index.cmp(&right.source_index))
            .then_with(|| left.object_id.cmp(&right.object_id))
            .then_with(|| rect_cmp(left.bbox, right.bbox))
    });
}

fn center_x(rect: Rect) -> f32 {
    rect.x0 + (rect.x1 - rect.x0) * 0.5
}

fn center_y(rect: Rect) -> f32 {
    rect.y0 + (rect.y1 - rect.y0) * 0.5
}

fn rect_cmp(left: Rect, right: Rect) -> std::cmp::Ordering {
    left.x0
        .total_cmp(&right.x0)
        .then_with(|| left.y0.total_cmp(&right.y0))
        .then_with(|| left.x1.total_cmp(&right.x1))
        .then_with(|| left.y1.total_cmp(&right.y1))
}

fn union_rects(mut rects: impl Iterator<Item = Rect>) -> Result<Rect, DocsightError> {
    let first = rects
        .next()
        .ok_or_else(|| invalid_index("cannot union empty rectangle list"))?;
    let mut out = first;
    for rect in rects {
        out.x0 = out.x0.min(rect.x0);
        out.y0 = out.y0.min(rect.y0);
        out.x1 = out.x1.max(rect.x1);
        out.y1 = out.y1.max(rect.y1);
    }
    Ok(out)
}

fn is_valid_bbox(rect: Rect) -> bool {
    rect.x0.is_finite()
        && rect.y0.is_finite()
        && rect.x1.is_finite()
        && rect.y1.is_finite()
        && rect.x0 <= rect.x1
        && rect.y0 <= rect.y1
}

fn rects_touch_or_overlap(left: Rect, right: Rect) -> bool {
    left.x0 <= right.x1 && right.x0 <= left.x1 && left.y0 <= right.y1 && right.y0 <= left.y1
}

fn distance_bits(left: Rect, right: Rect) -> u64 {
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
    let dist = dx.hypot(dy);
    if dist == 0.0 {
        0.0_f64.to_bits()
    } else {
        dist.to_bits()
    }
}

fn write_rect(out: &mut Vec<u8>, rect: Rect) {
    out.extend_from_slice(&rect.x0.to_be_bytes());
    out.extend_from_slice(&rect.y0.to_be_bytes());
    out.extend_from_slice(&rect.x1.to_be_bytes());
    out.extend_from_slice(&rect.y1.to_be_bytes());
}

fn read_rect(reader: &mut BinReader<'_>) -> Result<Rect, DocsightError> {
    let rect = Rect {
        x0: f32::from_be_bytes(reader.read_array::<4>()?),
        y0: f32::from_be_bytes(reader.read_array::<4>()?),
        x1: f32::from_be_bytes(reader.read_array::<4>()?),
        y1: f32::from_be_bytes(reader.read_array::<4>()?),
    };
    if !is_valid_bbox(rect) {
        return Err(invalid_index("spatial index rectangle is invalid"));
    }
    Ok(rect)
}

fn write_u32(out: &mut Vec<u8>, value: usize, label: &str) -> Result<(), DocsightError> {
    let value = u32::try_from(value).map_err(|_| DocsightError::ResourceLimit {
        resource: label.to_owned(),
        limit: u64::from(u32::MAX),
    })?;
    out.extend_from_slice(&value.to_be_bytes());
    Ok(())
}

fn write_postings(out: &mut Vec<u8>, postings: &[u32]) -> Result<(), DocsightError> {
    write_u32(out, postings.len(), "search index postings")?;
    let mut prev = 0_u32;
    for (idx, &doc_index) in postings.iter().enumerate() {
        let delta = if idx == 0 {
            doc_index
        } else {
            doc_index
                .checked_sub(prev)
                .filter(|&d| d > 0)
                .ok_or_else(|| invalid_index("search postings are not strictly sorted"))?
        };
        write_varint_u32(out, delta);
        prev = doc_index;
    }
    Ok(())
}

fn read_postings(reader: &mut BinReader<'_>, entry_limit: u32) -> Result<Vec<u32>, DocsightError> {
    let count = reader.read_u32()? as usize;
    let mut postings = Vec::with_capacity(count.min(1024));
    let mut prev = 0_u32;
    for idx in 0..count {
        let delta = reader.read_varint_u32()?;
        let doc_index = if idx == 0 {
            delta
        } else {
            if delta == 0 {
                return Err(invalid_index("search postings contain duplicate doc index"));
            }
            prev.checked_add(delta)
                .ok_or_else(|| invalid_index("search postings doc index overflow"))?
        };
        if doc_index >= entry_limit {
            return Err(invalid_index("search posting references missing entry"));
        }
        postings.push(doc_index);
        prev = doc_index;
    }
    Ok(postings)
}

fn write_varint_u32(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push(((value as u8) & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn verify_framed_bytes<'a>(
    bytes: &'a [u8],
    magic: &[u8; 4],
    version: u32,
) -> Result<&'a [u8], DocsightError> {
    let min_len = HEADER_BYTES + CHECKSUM_BYTES;
    if bytes.len() < min_len {
        return Err(invalid_index("sidecar index is truncated"));
    }
    if &bytes[..4] != magic {
        return Err(invalid_index("sidecar index magic mismatch"));
    }
    let stored_version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if stored_version != version {
        return Err(invalid_index("sidecar index version mismatch"));
    }
    let split = bytes.len() - CHECKSUM_BYTES;
    let body = &bytes[..split];
    let checksum = &bytes[split..];
    let computed = Sha256::digest(body);
    if checksum != computed.as_slice() {
        return Err(invalid_index("sidecar index checksum mismatch"));
    }
    Ok(body)
}

fn decode_sha256_hex(text: &str) -> Result<[u8; 32], DocsightError> {
    if text.len() != 64 {
        return Err(invalid_index(
            "document SHA-256 hex digest must be 64 bytes",
        ));
    }
    let mut out = [0_u8; 32];
    let raw = text.as_bytes();
    for (idx, slot) in out.iter_mut().enumerate() {
        let high = hex_nibble(raw[idx * 2])?;
        let low = hex_nibble(raw[idx * 2 + 1])?;
        *slot = (high << 4) | low;
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Result<u8, DocsightError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(invalid_index("document SHA-256 hex digest is invalid")),
    }
}

fn invalid_index(message: &str) -> DocsightError {
    DocsightError::VerificationFailed {
        message: message.to_owned(),
    }
}

struct BinReader<'a> {
    bytes: &'a [u8],
    cursor: usize,
}

impl<'a> BinReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, cursor: 0 }
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], DocsightError> {
        let end = self
            .cursor
            .checked_add(len)
            .ok_or_else(|| invalid_index("sidecar index offset overflow"))?;
        let slice = self
            .bytes
            .get(self.cursor..end)
            .ok_or_else(|| invalid_index("sidecar index ended unexpectedly"))?;
        self.cursor = end;
        Ok(slice)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], DocsightError> {
        let slice = self.read_bytes(N)?;
        let mut out = [0_u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    fn read_u8(&mut self) -> Result<u8, DocsightError> {
        Ok(self.read_array::<1>()?[0])
    }

    fn read_u16(&mut self) -> Result<u16, DocsightError> {
        Ok(u16::from_be_bytes(self.read_array::<2>()?))
    }

    fn read_u32(&mut self) -> Result<u32, DocsightError> {
        Ok(u32::from_be_bytes(self.read_array::<4>()?))
    }

    fn read_varint_u32(&mut self) -> Result<u32, DocsightError> {
        let mut value = 0_u32;
        for shift in (0..35).step_by(7) {
            let byte = self.read_u8()?;
            let payload = u32::from(byte & 0x7f);
            if shift == 28 && payload > 0x0f {
                return Err(invalid_index("sidecar index varint overflow"));
            }
            value |= payload << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(invalid_index("sidecar index varint exceeded 5 bytes"))
    }

    fn finish(self) -> Result<(), DocsightError> {
        if self.cursor != self.bytes.len() {
            return Err(invalid_index("sidecar index contains trailing bytes"));
        }
        Ok(())
    }
}
