use crate::hash::FxHashMap;
use crate::io::{ByteSource, DEFAULT_IO_WINDOW_BYTES, MemByteSource};
use crate::{Block, BlockContent, DocsightError, Document, MAX_OBJECT_ID_BYTES, ObjectId, Rect};
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::io::{self, Write};
use std::sync::Arc;

pub const SEARCH_INDEX_MAGIC: [u8; 4] = *b"DSSI";
pub const SEARCH_INDEX_VERSION: u32 = 2;
pub const SPATIAL_INDEX_MAGIC: [u8; 4] = *b"DSRI";
pub const SPATIAL_INDEX_VERSION: u32 = 2;

const MAX_INDEX_NESTING: usize = 64;
const STR_NODE_CAPACITY: usize = 16;
const CHECKSUM_BYTES: usize = 32;

const SEARCH_HEADER_BYTES: usize = 100;
const SEARCH_ENTRY_BYTES: usize = 1 + MAX_OBJECT_ID_BYTES + 4 + 4;
const SEARCH_TRIGRAM_DIR_BYTES: usize = 12 + 8 + 4;

const SPATIAL_HEADER_BYTES: usize = 60;
const SPATIAL_PAGE_DIR_BYTES: usize = 4 + 8 + 4 + 8 + 4 + 16;
const SPATIAL_ENTRY_BYTES: usize = 1 + 1 + MAX_OBJECT_ID_BYTES + 4 + 16;
const SPATIAL_NODE_BYTES: usize = 16 + 1 + 4 + 2;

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SearchHeader {
    document_sha256: [u8; 32],
    entries_offset: u64,
    entry_count: u32,
    trigrams_dir_offset: u64,
    trigram_count: u32,
    trigrams_postings_offset: u64,
    tokens_dir_offset: u64,
    token_count: u32,
    tokens_data_offset: u64,
    body_len: u64,
}

pub struct SearchSidecarReader {
    source: Arc<dyn ByteSource>,
    header: SearchHeader,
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
        let keys = literal_trigram_keys(needle)?;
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
        self.write_to(&mut out)?;
        Ok(out)
    }

    pub fn write_to<W: Write>(&self, writer: W) -> Result<u64, DocsightError> {
        let entry_count = checked_u32(self.entries.len(), "search index entries")?;
        let trigram_count = checked_u32(self.trigrams.len(), "search index trigrams")?;
        let token_count = checked_u32(self.tokens.len(), "search index tokens")?;

        let entries_offset = SEARCH_HEADER_BYTES as u64;
        let entries_byte_len = u64::from(entry_count)
            .checked_mul(SEARCH_ENTRY_BYTES as u64)
            .ok_or_else(|| invalid_index("search index entries size overflow"))?;
        let trigrams_dir_offset = entries_offset
            .checked_add(entries_byte_len)
            .ok_or_else(|| invalid_index("search index offset overflow"))?;
        let trigrams_dir_byte_len = u64::from(trigram_count)
            .checked_mul(SEARCH_TRIGRAM_DIR_BYTES as u64)
            .ok_or_else(|| invalid_index("search index trigram directory overflow"))?;
        let trigrams_postings_offset = trigrams_dir_offset
            .checked_add(trigrams_dir_byte_len)
            .ok_or_else(|| invalid_index("search index offset overflow"))?;

        let mut trigram_rel_offsets: Vec<(u64, u32)> = Vec::with_capacity(self.trigrams.len());
        let mut trigram_postings_len = 0_u64;
        for (_, postings) in &self.trigrams {
            let len = encoded_postings_len(postings)?;
            let len_u32 = u32::try_from(len)
                .map_err(|_| invalid_index("search trigram posting length exceeds u32"))?;
            trigram_rel_offsets.push((trigram_postings_len, len_u32));
            trigram_postings_len = trigram_postings_len
                .checked_add(len)
                .ok_or_else(|| invalid_index("search trigram postings overflow"))?;
        }

        let tokens_dir_offset = trigrams_postings_offset
            .checked_add(trigram_postings_len)
            .ok_or_else(|| invalid_index("search index offset overflow"))?;
        let tokens_dir_byte_len = u64::from(token_count)
            .checked_mul(8)
            .ok_or_else(|| invalid_index("search token directory overflow"))?;
        let tokens_data_offset = tokens_dir_offset
            .checked_add(tokens_dir_byte_len)
            .ok_or_else(|| invalid_index("search index offset overflow"))?;

        let mut token_rel_offsets: Vec<u64> = Vec::with_capacity(self.tokens.len());
        let mut tokens_data_len = 0_u64;
        for (token, postings) in &self.tokens {
            let token_len = u32::try_from(token.len())
                .map_err(|_| invalid_index("search token byte length exceeds u32"))?;
            let posting_len = encoded_postings_len(postings)?;
            let record_len = 4_u64
                .checked_add(u64::from(token_len))
                .and_then(|v| v.checked_add(posting_len))
                .ok_or_else(|| invalid_index("search token record length overflow"))?;
            token_rel_offsets.push(tokens_data_len);
            tokens_data_len = tokens_data_len
                .checked_add(record_len)
                .ok_or_else(|| invalid_index("search token section overflow"))?;
        }

        let body_len = tokens_data_offset
            .checked_add(tokens_data_len)
            .ok_or_else(|| invalid_index("search index body length overflow"))?;

        let mut out = HashingBinWriter::new(writer);
        out.write_all(&SEARCH_INDEX_MAGIC)?;
        out.write_all(&SEARCH_INDEX_VERSION.to_be_bytes())?;
        out.write_all(&self.document_sha256)?;
        out.write_all(&entries_offset.to_be_bytes())?;
        out.write_all(&entry_count.to_be_bytes())?;
        out.write_all(&trigrams_dir_offset.to_be_bytes())?;
        out.write_all(&trigram_count.to_be_bytes())?;
        out.write_all(&trigrams_postings_offset.to_be_bytes())?;
        out.write_all(&tokens_dir_offset.to_be_bytes())?;
        out.write_all(&token_count.to_be_bytes())?;
        out.write_all(&tokens_data_offset.to_be_bytes())?;
        out.write_all(&body_len.to_be_bytes())?;

        for entry in &self.entries {
            let id_bytes = entry.object_id.as_str().as_bytes();
            let id_len = u8::try_from(id_bytes.len())
                .ok()
                .filter(|_| id_bytes.len() <= MAX_OBJECT_ID_BYTES)
                .ok_or_else(|| invalid_index("object id"))?;
            let mut slot = [0_u8; SEARCH_ENTRY_BYTES];
            slot[0] = id_len;
            slot[1..1 + id_bytes.len()].copy_from_slice(id_bytes);
            slot[1 + MAX_OBJECT_ID_BYTES..5 + MAX_OBJECT_ID_BYTES]
                .copy_from_slice(&entry.page_start.to_be_bytes());
            slot[5 + MAX_OBJECT_ID_BYTES..9 + MAX_OBJECT_ID_BYTES]
                .copy_from_slice(&entry.page_end.to_be_bytes());
            out.write_all(&slot)?;
        }

        for ((trigram, _), (rel_offset, byte_len)) in self.trigrams.iter().zip(trigram_rel_offsets)
        {
            for scalar in trigram {
                out.write_all(&scalar.to_be_bytes())?;
            }
            out.write_all(&rel_offset.to_be_bytes())?;
            out.write_all(&byte_len.to_be_bytes())?;
        }

        for (_, postings) in &self.trigrams {
            write_postings_to(&mut out, postings)?;
        }

        for rel_offset in token_rel_offsets {
            out.write_all(&rel_offset.to_be_bytes())?;
        }

        for (token, postings) in &self.tokens {
            let token_len = u32::try_from(token.len())
                .map_err(|_| invalid_index("search token byte length exceeds u32"))?;
            out.write_all(&token_len.to_be_bytes())?;
            out.write_all(token.as_bytes())?;
            write_postings_to(&mut out, postings)?;
        }

        out.finish_with_checksum()
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DocsightError> {
        let source: Arc<dyn ByteSource> = Arc::new(MemByteSource::from(bytes));
        Self::from_source(source)
    }

    pub fn from_source(source: Arc<dyn ByteSource>) -> Result<Self, DocsightError> {
        let reader = SearchSidecarReader::open(source)?;
        reader.verify_checksum()?;
        reader.materialize()
    }
}

impl SearchSidecarReader {
    pub fn open(source: Arc<dyn ByteSource>) -> Result<Self, DocsightError> {
        let header = parse_search_header(&*source)?;
        Ok(Self { source, header })
    }

    pub fn document_sha256(&self) -> &[u8; 32] {
        &self.header.document_sha256
    }

    pub fn verify_document_sha256(&self, expected_hex: &str) -> Result<(), DocsightError> {
        let expected = decode_sha256_hex(expected_hex)?;
        if self.header.document_sha256 != expected {
            return Err(DocsightError::VerificationFailed {
                message: "search sidecar index document digest mismatch".to_owned(),
            });
        }
        Ok(())
    }

    pub fn verify_checksum(&self) -> Result<(), DocsightError> {
        verify_source_checksum(&*self.source, self.header.body_len)
    }

    pub fn entry_count(&self) -> u32 {
        self.header.entry_count
    }

    pub fn read_entry(&self, index: u32) -> Result<SearchIndexEntry, DocsightError> {
        if index >= self.header.entry_count {
            return Err(invalid_index("search index entry out of bounds"));
        }
        let offset = self
            .header
            .entries_offset
            .checked_add(u64::from(index).saturating_mul(SEARCH_ENTRY_BYTES as u64))
            .ok_or_else(|| invalid_index("search entry offset overflow"))?;
        let mut slot = [0_u8; SEARCH_ENTRY_BYTES];
        read_source_exact(&*self.source, offset, &mut slot)?;
        decode_search_entry(&slot)
    }

    pub fn query_token(&self, token: &str) -> Result<Vec<u32>, DocsightError> {
        let folded: String = token.chars().flat_map(char::to_lowercase).collect();
        if folded.is_empty() || self.header.token_count == 0 {
            return Ok(Vec::new());
        }
        let mut low = 0_u32;
        let mut high = self.header.token_count;
        while low < high {
            let mid = low + (high - low) / 2;
            let (rec_offset, rec_end) = self.token_record_bounds(mid)?;
            let (candidate, postings_offset) = self.read_token_key(rec_offset, rec_end)?;
            match candidate.as_str().cmp(folded.as_str()) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => {
                    let postings_len = usize::try_from(rec_end.saturating_sub(postings_offset))
                        .map_err(|_| invalid_index("search posting slice exceeds usize"))?;
                    let mut buf = vec![0_u8; postings_len];
                    read_source_exact(&*self.source, postings_offset, &mut buf)?;
                    let mut reader = BinReader::new(&buf);
                    let postings = read_postings(&mut reader, self.header.entry_count)?;
                    reader.finish()?;
                    return Ok(postings);
                }
            }
        }
        Ok(Vec::new())
    }

    pub fn candidate_indices_for_literal(
        &self,
        needle: &str,
    ) -> Result<Option<Vec<u32>>, DocsightError> {
        let Some(keys) = literal_trigram_keys(needle) else {
            return Ok(None);
        };
        let mut postings: Vec<Vec<u32>> = Vec::with_capacity(keys.len());
        for key in keys {
            match self.lookup_trigram_postings(key)? {
                Some(list) if !list.is_empty() => postings.push(list),
                _ => return Ok(Some(Vec::new())),
            }
        }
        postings.sort_unstable_by_key(Vec::len);
        let mut current = postings.swap_remove(0);
        let mut scratch = Vec::new();
        for next in &postings {
            intersect_sorted(&current, next, &mut scratch);
            std::mem::swap(&mut current, &mut scratch);
            if current.is_empty() {
                break;
            }
        }
        Ok(Some(current))
    }

    pub fn materialize(&self) -> Result<SearchSidecarIndex, DocsightError> {
        let entry_count = self.header.entry_count as usize;
        let mut entries = Vec::with_capacity(entry_count.min(1024));
        for idx in 0..self.header.entry_count {
            entries.push(self.read_entry(idx)?);
        }

        let trigram_count = self.header.trigram_count as usize;
        let mut trigrams = Vec::with_capacity(trigram_count.min(1024));
        let mut prev_trigram: Option<[u32; 3]> = None;
        let mut expected_rel = 0_u64;
        for idx in 0..self.header.trigram_count {
            let (key, rel_offset, byte_len) = self.read_trigram_dir_entry(idx)?;
            if char::from_u32(key[0]).is_none()
                || char::from_u32(key[1]).is_none()
                || char::from_u32(key[2]).is_none()
            {
                return Err(invalid_index(
                    "search index trigram contains invalid scalar",
                ));
            }
            if prev_trigram.is_some_and(|prev| key <= prev) {
                return Err(invalid_index(
                    "search index trigrams are not strictly sorted",
                ));
            }
            if rel_offset != expected_rel {
                return Err(invalid_index(
                    "search index trigram posting offsets are not contiguous",
                ));
            }
            prev_trigram = Some(key);
            let abs_offset = self
                .header
                .trigrams_postings_offset
                .checked_add(rel_offset)
                .ok_or_else(|| invalid_index("search trigram posting offset overflow"))?;
            let abs_end = abs_offset
                .checked_add(u64::from(byte_len))
                .ok_or_else(|| invalid_index("search trigram posting end overflow"))?;
            if abs_end > self.header.tokens_dir_offset {
                return Err(invalid_index(
                    "search trigram posting exceeds section bounds",
                ));
            }
            let len_usize = usize::try_from(byte_len)
                .map_err(|_| invalid_index("search trigram posting exceeds usize"))?;
            let mut buf = vec![0_u8; len_usize];
            read_source_exact(&*self.source, abs_offset, &mut buf)?;
            let mut reader = BinReader::new(&buf);
            let postings = read_postings(&mut reader, self.header.entry_count)?;
            reader.finish()?;
            expected_rel = expected_rel
                .checked_add(u64::from(byte_len))
                .ok_or_else(|| invalid_index("search trigram posting length overflow"))?;
            trigrams.push((key, postings));
        }
        let expected_postings_end = self
            .header
            .trigrams_postings_offset
            .checked_add(expected_rel)
            .ok_or_else(|| invalid_index("search trigram section end overflow"))?;
        if expected_postings_end != self.header.tokens_dir_offset {
            return Err(invalid_index(
                "search index trigram postings contain trailing bytes",
            ));
        }

        let token_count = self.header.token_count as usize;
        let mut tokens = Vec::with_capacity(token_count.min(1024));
        let mut prev_token: Option<String> = None;
        let mut prev_rec_end = self.header.tokens_data_offset;
        for idx in 0..self.header.token_count {
            let (rec_offset, rec_end) = self.token_record_bounds(idx)?;
            if rec_offset != prev_rec_end {
                return Err(invalid_index(
                    "search index token records are not contiguous",
                ));
            }
            prev_rec_end = rec_end;
            let (token, postings_offset) = self.read_token_key(rec_offset, rec_end)?;
            if token.is_empty() {
                return Err(invalid_index("search index contains empty token"));
            }
            if prev_token
                .as_deref()
                .is_some_and(|prev| token.as_str() <= prev)
            {
                return Err(invalid_index("search index tokens are not strictly sorted"));
            }
            let postings_len = usize::try_from(rec_end.saturating_sub(postings_offset))
                .map_err(|_| invalid_index("search token posting exceeds usize"))?;
            let mut buf = vec![0_u8; postings_len];
            read_source_exact(&*self.source, postings_offset, &mut buf)?;
            let mut reader = BinReader::new(&buf);
            let postings = read_postings(&mut reader, self.header.entry_count)?;
            reader.finish()?;
            prev_token = Some(token.clone());
            tokens.push((token, postings));
        }
        if self.header.token_count == 0 && self.header.tokens_data_offset != self.header.body_len {
            return Err(invalid_index("search index contains trailing bytes"));
        }

        Ok(SearchSidecarIndex {
            document_sha256: self.header.document_sha256,
            entries,
            trigrams,
            tokens,
        })
    }

    fn read_trigram_dir_entry(&self, index: u32) -> Result<([u32; 3], u64, u32), DocsightError> {
        let offset = self
            .header
            .trigrams_dir_offset
            .checked_add(u64::from(index).saturating_mul(SEARCH_TRIGRAM_DIR_BYTES as u64))
            .ok_or_else(|| invalid_index("search trigram directory offset overflow"))?;
        let mut buf = [0_u8; SEARCH_TRIGRAM_DIR_BYTES];
        read_source_exact(&*self.source, offset, &mut buf)?;
        let a = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let b = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let c = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let rel_offset = u64::from_be_bytes([
            buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18], buf[19],
        ]);
        let byte_len = u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]);
        Ok(([a, b, c], rel_offset, byte_len))
    }

    fn lookup_trigram_postings(&self, key: [u32; 3]) -> Result<Option<Vec<u32>>, DocsightError> {
        let mut low = 0_u32;
        let mut high = self.header.trigram_count;
        while low < high {
            let mid = low + (high - low) / 2;
            let (candidate, rel_offset, byte_len) = self.read_trigram_dir_entry(mid)?;
            match candidate.cmp(&key) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => {
                    let abs_offset = self
                        .header
                        .trigrams_postings_offset
                        .checked_add(rel_offset)
                        .ok_or_else(|| invalid_index("search trigram posting offset overflow"))?;
                    let abs_end = abs_offset
                        .checked_add(u64::from(byte_len))
                        .ok_or_else(|| invalid_index("search trigram posting end overflow"))?;
                    if abs_end > self.header.tokens_dir_offset {
                        return Err(invalid_index(
                            "search trigram posting exceeds section bounds",
                        ));
                    }
                    let len_usize = usize::try_from(byte_len)
                        .map_err(|_| invalid_index("search trigram posting exceeds usize"))?;
                    let mut buf = vec![0_u8; len_usize];
                    read_source_exact(&*self.source, abs_offset, &mut buf)?;
                    let mut reader = BinReader::new(&buf);
                    let postings = read_postings(&mut reader, self.header.entry_count)?;
                    reader.finish()?;
                    return Ok(Some(postings));
                }
            }
        }
        Ok(None)
    }

    fn token_record_bounds(&self, index: u32) -> Result<(u64, u64), DocsightError> {
        if index >= self.header.token_count {
            return Err(invalid_index("search token index out of bounds"));
        }
        let dir_offset = self
            .header
            .tokens_dir_offset
            .checked_add(u64::from(index).saturating_mul(8))
            .ok_or_else(|| invalid_index("search token dir offset overflow"))?;
        let mut raw = [0_u8; 8];
        read_source_exact(&*self.source, dir_offset, &mut raw)?;
        let rel_start = u64::from_be_bytes(raw);
        let start = self
            .header
            .tokens_data_offset
            .checked_add(rel_start)
            .ok_or_else(|| invalid_index("search token record offset overflow"))?;
        let end = if index + 1 < self.header.token_count {
            read_source_exact(&*self.source, dir_offset + 8, &mut raw)?;
            let rel_end = u64::from_be_bytes(raw);
            self.header
                .tokens_data_offset
                .checked_add(rel_end)
                .ok_or_else(|| invalid_index("search token record end overflow"))?
        } else {
            self.header.body_len
        };
        if start >= end || end > self.header.body_len {
            return Err(invalid_index("search token record range is invalid"));
        }
        Ok((start, end))
    }

    fn read_token_key(
        &self,
        rec_offset: u64,
        rec_end: u64,
    ) -> Result<(String, u64), DocsightError> {
        let len_end = rec_offset
            .checked_add(4)
            .ok_or_else(|| invalid_index("search token length offset overflow"))?;
        if len_end > rec_end {
            return Err(invalid_index("search token record is truncated"));
        }
        let mut len_buf = [0_u8; 4];
        read_source_exact(&*self.source, rec_offset, &mut len_buf)?;
        let token_len = u64::from(u32::from_be_bytes(len_buf));
        let key_end = len_end
            .checked_add(token_len)
            .ok_or_else(|| invalid_index("search token key end overflow"))?;
        if key_end > rec_end {
            return Err(invalid_index("search token key exceeds record bounds"));
        }
        let token_usize = usize::try_from(token_len)
            .map_err(|_| invalid_index("search token length exceeds usize"))?;
        let mut key_buf = vec![0_u8; token_usize];
        read_source_exact(&*self.source, len_end, &mut key_buf)?;
        let token = String::from_utf8(key_buf)
            .map_err(|_| invalid_index("search index token is not UTF-8"))?;
        Ok((token, key_end))
    }
}

fn parse_search_header(source: &dyn ByteSource) -> Result<SearchHeader, DocsightError> {
    let min_len = (SEARCH_HEADER_BYTES + CHECKSUM_BYTES) as u64;
    if source.len() < min_len {
        return Err(invalid_index("sidecar index is truncated"));
    }
    let mut buf = [0_u8; SEARCH_HEADER_BYTES];
    read_source_exact(source, 0, &mut buf)?;
    if buf[0..4] != SEARCH_INDEX_MAGIC {
        return Err(invalid_index("sidecar index magic mismatch"));
    }
    let version = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if version != SEARCH_INDEX_VERSION {
        return Err(invalid_index("sidecar index version mismatch"));
    }
    let mut document_sha256 = [0_u8; 32];
    document_sha256.copy_from_slice(&buf[8..40]);
    let entries_offset = read_u64_be(&buf, 40);
    let entry_count = read_u32_be(&buf, 48);
    let trigrams_dir_offset = read_u64_be(&buf, 52);
    let trigram_count = read_u32_be(&buf, 60);
    let trigrams_postings_offset = read_u64_be(&buf, 64);
    let tokens_dir_offset = read_u64_be(&buf, 72);
    let token_count = read_u32_be(&buf, 80);
    let tokens_data_offset = read_u64_be(&buf, 84);
    let body_len = read_u64_be(&buf, 92);

    if body_len
        .checked_add(CHECKSUM_BYTES as u64)
        .is_none_or(|total| total != source.len())
    {
        return Err(invalid_index(
            "search sidecar index length disagrees with header",
        ));
    }
    let expected_trigrams_dir = entries_offset
        .checked_add(u64::from(entry_count).saturating_mul(SEARCH_ENTRY_BYTES as u64))
        .ok_or_else(|| invalid_index("search entry section overflow"))?;
    let expected_trigrams_postings = trigrams_dir_offset
        .checked_add(u64::from(trigram_count).saturating_mul(SEARCH_TRIGRAM_DIR_BYTES as u64))
        .ok_or_else(|| invalid_index("search trigram directory overflow"))?;
    let expected_tokens_data = tokens_dir_offset
        .checked_add(u64::from(token_count).saturating_mul(8))
        .ok_or_else(|| invalid_index("search token directory overflow"))?;
    if entries_offset != SEARCH_HEADER_BYTES as u64
        || trigrams_dir_offset != expected_trigrams_dir
        || trigrams_postings_offset != expected_trigrams_postings
        || tokens_dir_offset < trigrams_postings_offset
        || tokens_data_offset != expected_tokens_data
        || tokens_data_offset > body_len
    {
        return Err(invalid_index(
            "search sidecar index section offsets are invalid",
        ));
    }
    Ok(SearchHeader {
        document_sha256,
        entries_offset,
        entry_count,
        trigrams_dir_offset,
        trigram_count,
        trigrams_postings_offset,
        tokens_dir_offset,
        token_count,
        tokens_data_offset,
        body_len,
    })
}

fn decode_search_entry(slot: &[u8; SEARCH_ENTRY_BYTES]) -> Result<SearchIndexEntry, DocsightError> {
    let id_len = usize::from(slot[0]);
    if id_len == 0 || id_len > MAX_OBJECT_ID_BYTES {
        return Err(invalid_index("search index object id length is invalid"));
    }
    if slot[1 + id_len..1 + MAX_OBJECT_ID_BYTES]
        .iter()
        .any(|&byte| byte != 0)
    {
        return Err(invalid_index("search index object id padding is non-zero"));
    }
    let id_text = std::str::from_utf8(&slot[1..1 + id_len])
        .map_err(|_| invalid_index("search index object id is not UTF-8"))?;
    let object_id = ObjectId::from_raw(id_text)
        .map_err(|_| invalid_index("search index object id is invalid"))?;
    let page_start = read_u32_be(slot, 1 + MAX_OBJECT_ID_BYTES);
    let page_end = read_u32_be(slot, 5 + MAX_OBJECT_ID_BYTES);
    if page_end < page_start {
        return Err(invalid_index("search index page range is inverted"));
    }
    Ok(SearchIndexEntry {
        object_id,
        page_start,
        page_end,
    })
}

fn literal_trigram_keys(needle: &str) -> Option<Vec<[u32; 3]>> {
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
    Some(keys)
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SpatialHeader {
    document_sha256: [u8; 32],
    page_count: u32,
    page_dir_offset: u64,
    body_len: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SpatialPageDirEntry {
    page: u32,
    entries_offset: u64,
    entry_count: u32,
    nodes_offset: u64,
    node_count: u32,
    bounds: Rect,
}

pub struct SpatialSidecarReader {
    source: Arc<dyn ByteSource>,
    header: SpatialHeader,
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
        self.write_to(&mut out)?;
        Ok(out)
    }

    pub fn write_to<W: Write>(&self, writer: W) -> Result<u64, DocsightError> {
        let page_count = checked_u32(self.pages.len(), "spatial index pages")?;
        let page_dir_offset = SPATIAL_HEADER_BYTES as u64;
        let page_dir_bytes = u64::from(page_count)
            .checked_mul(SPATIAL_PAGE_DIR_BYTES as u64)
            .ok_or_else(|| invalid_index("spatial page directory overflow"))?;
        let mut cursor = page_dir_offset
            .checked_add(page_dir_bytes)
            .ok_or_else(|| invalid_index("spatial index offset overflow"))?;

        let mut dir_entries = Vec::with_capacity(self.pages.len());
        for page in &self.pages {
            let entry_count = checked_u32(page.entries.len(), "spatial index entries")?;
            let node_count = checked_u32(page.nodes.len(), "spatial index nodes")?;
            if entry_count == 0 || node_count == 0 {
                return Err(invalid_index("spatial page must contain entries and nodes"));
            }
            let bounds = page
                .nodes
                .last()
                .map(|node| node.bbox)
                .ok_or_else(|| invalid_index("spatial page missing root node"))?;
            let entries_offset = cursor;
            let entries_len = u64::from(entry_count)
                .checked_mul(SPATIAL_ENTRY_BYTES as u64)
                .ok_or_else(|| invalid_index("spatial entries section overflow"))?;
            let nodes_offset = entries_offset
                .checked_add(entries_len)
                .ok_or_else(|| invalid_index("spatial nodes offset overflow"))?;
            let nodes_len = u64::from(node_count)
                .checked_mul(SPATIAL_NODE_BYTES as u64)
                .ok_or_else(|| invalid_index("spatial nodes section overflow"))?;
            cursor = nodes_offset
                .checked_add(nodes_len)
                .ok_or_else(|| invalid_index("spatial body length overflow"))?;
            dir_entries.push(SpatialPageDirEntry {
                page: page.page,
                entries_offset,
                entry_count,
                nodes_offset,
                node_count,
                bounds,
            });
        }
        let body_len = cursor;

        let mut out = HashingBinWriter::new(writer);
        out.write_all(&SPATIAL_INDEX_MAGIC)?;
        out.write_all(&SPATIAL_INDEX_VERSION.to_be_bytes())?;
        out.write_all(&self.document_sha256)?;
        out.write_all(&page_count.to_be_bytes())?;
        out.write_all(&page_dir_offset.to_be_bytes())?;
        out.write_all(&body_len.to_be_bytes())?;

        for dir in &dir_entries {
            out.write_all(&dir.page.to_be_bytes())?;
            out.write_all(&dir.entries_offset.to_be_bytes())?;
            out.write_all(&dir.entry_count.to_be_bytes())?;
            out.write_all(&dir.nodes_offset.to_be_bytes())?;
            out.write_all(&dir.node_count.to_be_bytes())?;
            write_rect_to(&mut out, dir.bounds)?;
        }

        for page in &self.pages {
            for entry in &page.entries {
                let id_bytes = entry.object_id.as_str().as_bytes();
                let id_len = u8::try_from(id_bytes.len())
                    .ok()
                    .filter(|_| id_bytes.len() <= MAX_OBJECT_ID_BYTES)
                    .ok_or_else(|| invalid_index("object id"))?;
                let mut slot = [0_u8; SPATIAL_ENTRY_BYTES];
                slot[0] = entry.kind as u8;
                slot[1] = id_len;
                slot[2..2 + id_bytes.len()].copy_from_slice(id_bytes);
                slot[2 + MAX_OBJECT_ID_BYTES..6 + MAX_OBJECT_ID_BYTES]
                    .copy_from_slice(&entry.source_index.to_be_bytes());
                slot[6 + MAX_OBJECT_ID_BYTES..10 + MAX_OBJECT_ID_BYTES]
                    .copy_from_slice(&entry.bbox.x0.to_be_bytes());
                slot[10 + MAX_OBJECT_ID_BYTES..14 + MAX_OBJECT_ID_BYTES]
                    .copy_from_slice(&entry.bbox.y0.to_be_bytes());
                slot[14 + MAX_OBJECT_ID_BYTES..18 + MAX_OBJECT_ID_BYTES]
                    .copy_from_slice(&entry.bbox.x1.to_be_bytes());
                slot[18 + MAX_OBJECT_ID_BYTES..22 + MAX_OBJECT_ID_BYTES]
                    .copy_from_slice(&entry.bbox.y1.to_be_bytes());
                out.write_all(&slot)?;
            }
            for node in &page.nodes {
                let mut slot = [0_u8; SPATIAL_NODE_BYTES];
                slot[0..4].copy_from_slice(&node.bbox.x0.to_be_bytes());
                slot[4..8].copy_from_slice(&node.bbox.y0.to_be_bytes());
                slot[8..12].copy_from_slice(&node.bbox.x1.to_be_bytes());
                slot[12..16].copy_from_slice(&node.bbox.y1.to_be_bytes());
                match node.children {
                    RTreeChildren::Leaf { start, len } => {
                        slot[16] = 0;
                        slot[17..21].copy_from_slice(&start.to_be_bytes());
                        slot[21..23].copy_from_slice(&len.to_be_bytes());
                    }
                    RTreeChildren::Internal { start, len } => {
                        slot[16] = 1;
                        slot[17..21].copy_from_slice(&start.to_be_bytes());
                        slot[21..23].copy_from_slice(&len.to_be_bytes());
                    }
                }
                out.write_all(&slot)?;
            }
        }

        out.finish_with_checksum()
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DocsightError> {
        let source: Arc<dyn ByteSource> = Arc::new(MemByteSource::from(bytes));
        Self::from_source(source)
    }

    pub fn from_source(source: Arc<dyn ByteSource>) -> Result<Self, DocsightError> {
        let reader = SpatialSidecarReader::open(source)?;
        reader.verify_checksum()?;
        reader.materialize()
    }

    fn page_index(&self, page: u32) -> Option<&PageSpatialIndex> {
        self.pages
            .binary_search_by_key(&page, |entry| entry.page)
            .ok()
            .map(|index| &self.pages[index])
    }
}

impl SpatialSidecarReader {
    pub fn open(source: Arc<dyn ByteSource>) -> Result<Self, DocsightError> {
        let header = parse_spatial_header(&*source)?;
        Ok(Self { source, header })
    }

    pub fn document_sha256(&self) -> &[u8; 32] {
        &self.header.document_sha256
    }

    pub fn verify_document_sha256(&self, expected_hex: &str) -> Result<(), DocsightError> {
        let expected = decode_sha256_hex(expected_hex)?;
        if self.header.document_sha256 != expected {
            return Err(DocsightError::VerificationFailed {
                message: "spatial sidecar index document digest mismatch".to_owned(),
            });
        }
        Ok(())
    }

    pub fn verify_checksum(&self) -> Result<(), DocsightError> {
        verify_source_checksum(&*self.source, self.header.body_len)
    }

    pub fn page_count(&self) -> usize {
        self.header.page_count as usize
    }

    pub fn page_bounds(&self, page: u32) -> Result<Option<Rect>, DocsightError> {
        Ok(self.find_page_dir(page)?.map(|dir| dir.bounds))
    }

    pub fn query_point(
        &self,
        page: u32,
        x: f32,
        y: f32,
    ) -> Result<Vec<SpatialEntry>, DocsightError> {
        let Some(dir) = self.find_page_dir(page)? else {
            return Ok(Vec::new());
        };
        if !x.is_finite() || !y.is_finite() || dir.node_count == 0 {
            return Ok(Vec::new());
        }
        let mut results = Vec::new();
        let mut stack = vec![dir.node_count - 1];
        while let Some(node_idx) = stack.pop() {
            let node = self.read_node(&dir, node_idx)?;
            if !node.bbox.contains_point(x, y) {
                continue;
            }
            match node.children {
                RTreeChildren::Leaf { start, len } => {
                    for offset in 0..u32::from(len) {
                        let entry = self.read_entry(&dir, start + offset)?;
                        if entry.bbox.contains_point(x, y) {
                            results.push(entry);
                        }
                    }
                }
                RTreeChildren::Internal { start, len } => {
                    for offset in 0..u32::from(len) {
                        stack.push(start + offset);
                    }
                }
            }
        }
        sort_owned_spatial_results(&mut results);
        Ok(results)
    }

    pub fn query_rect(&self, page: u32, rect: Rect) -> Result<Vec<SpatialEntry>, DocsightError> {
        self.query_rect_with(page, rect, Rect::intersects)
    }

    pub fn query_rect_inclusive(
        &self,
        page: u32,
        rect: Rect,
    ) -> Result<Vec<SpatialEntry>, DocsightError> {
        self.query_rect_with(page, rect, rects_touch_or_overlap)
    }

    fn query_rect_with(
        &self,
        page: u32,
        rect: Rect,
        matches: fn(Rect, Rect) -> bool,
    ) -> Result<Vec<SpatialEntry>, DocsightError> {
        let Some(dir) = self.find_page_dir(page)? else {
            return Ok(Vec::new());
        };
        if !is_valid_bbox(rect) || dir.node_count == 0 {
            return Ok(Vec::new());
        }
        let mut results = Vec::new();
        let mut stack = vec![dir.node_count - 1];
        while let Some(node_idx) = stack.pop() {
            let node = self.read_node(&dir, node_idx)?;
            if !matches(node.bbox, rect) {
                continue;
            }
            match node.children {
                RTreeChildren::Leaf { start, len } => {
                    for offset in 0..u32::from(len) {
                        let entry = self.read_entry(&dir, start + offset)?;
                        if matches(entry.bbox, rect) {
                            results.push(entry);
                        }
                    }
                }
                RTreeChildren::Internal { start, len } => {
                    for offset in 0..u32::from(len) {
                        stack.push(start + offset);
                    }
                }
            }
        }
        sort_owned_spatial_results(&mut results);
        Ok(results)
    }

    pub fn nearest(&self, page: u32, rect: Rect) -> Result<Vec<SpatialEntry>, DocsightError> {
        self.nearest_where(page, rect, |_| true)
    }

    pub fn nearest_where(
        &self,
        page: u32,
        rect: Rect,
        predicate: impl Fn(&SpatialEntry) -> bool,
    ) -> Result<Vec<SpatialEntry>, DocsightError> {
        let Some(dir) = self.find_page_dir(page)? else {
            return Ok(Vec::new());
        };
        if !is_valid_bbox(rect) || dir.node_count == 0 {
            return Ok(Vec::new());
        }
        let root_idx = dir.node_count - 1;
        let root = self.read_node(&dir, root_idx)?;
        let mut heap = BinaryHeap::new();
        heap.push(Reverse(NearestCandidate {
            distance_bits: distance_bits(root.bbox, rect),
            is_leaf: false,
            index: root_idx as usize,
        }));
        let mut best_bits: Option<u64> = None;
        let mut results: Vec<SpatialEntry> = Vec::new();

        while let Some(Reverse(item)) = heap.pop() {
            if best_bits.is_some_and(|best| item.distance_bits > best) {
                break;
            }
            if item.is_leaf {
                let entry_idx = u32::try_from(item.index)
                    .map_err(|_| invalid_index("spatial entry index overflow"))?;
                let entry = self.read_entry(&dir, entry_idx)?;
                if predicate(&entry) {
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
            let node_idx = u32::try_from(item.index)
                .map_err(|_| invalid_index("spatial node index overflow"))?;
            let node = self.read_node(&dir, node_idx)?;
            match node.children {
                RTreeChildren::Leaf { start, len } => {
                    for offset in 0..u32::from(len) {
                        let entry_idx = start + offset;
                        let entry = self.read_entry(&dir, entry_idx)?;
                        let dist = distance_bits(entry.bbox, rect);
                        if best_bits.is_none_or(|best| dist <= best) {
                            heap.push(Reverse(NearestCandidate {
                                distance_bits: dist,
                                is_leaf: true,
                                index: entry_idx as usize,
                            }));
                        }
                    }
                }
                RTreeChildren::Internal { start, len } => {
                    for offset in 0..u32::from(len) {
                        let child_idx = start + offset;
                        let child = self.read_node(&dir, child_idx)?;
                        let dist = distance_bits(child.bbox, rect);
                        if best_bits.is_none_or(|best| dist <= best) {
                            heap.push(Reverse(NearestCandidate {
                                distance_bits: dist,
                                is_leaf: false,
                                index: child_idx as usize,
                            }));
                        }
                    }
                }
            }
        }
        sort_owned_spatial_results(&mut results);
        Ok(results)
    }

    pub fn materialize(&self) -> Result<SpatialSidecarIndex, DocsightError> {
        let mut pages = Vec::with_capacity((self.header.page_count as usize).min(256));
        let mut prev_page: Option<u32> = None;
        let mut expected_cursor = self
            .header
            .page_dir_offset
            .checked_add(
                u64::from(self.header.page_count).saturating_mul(SPATIAL_PAGE_DIR_BYTES as u64),
            )
            .ok_or_else(|| invalid_index("spatial page dir end overflow"))?;
        for idx in 0..self.header.page_count {
            let dir = self.read_page_dir_entry(idx)?;
            if prev_page.is_some_and(|prev| dir.page <= prev) {
                return Err(invalid_index("spatial index pages are not strictly sorted"));
            }
            prev_page = Some(dir.page);
            if dir.entries_offset != expected_cursor {
                return Err(invalid_index("spatial page entries offset mismatch"));
            }
            if dir.entry_count == 0 || dir.node_count == 0 {
                return Err(invalid_index("spatial page must contain entries and nodes"));
            }
            let expected_nodes_offset = dir
                .entries_offset
                .checked_add(u64::from(dir.entry_count).saturating_mul(SPATIAL_ENTRY_BYTES as u64))
                .ok_or_else(|| invalid_index("spatial entries end overflow"))?;
            if dir.nodes_offset != expected_nodes_offset {
                return Err(invalid_index("spatial page nodes offset mismatch"));
            }
            let page_end = dir
                .nodes_offset
                .checked_add(u64::from(dir.node_count).saturating_mul(SPATIAL_NODE_BYTES as u64))
                .ok_or_else(|| invalid_index("spatial nodes end overflow"))?;
            if page_end > self.header.body_len {
                return Err(invalid_index("spatial page exceeds body bounds"));
            }
            expected_cursor = page_end;

            let mut entries = Vec::with_capacity((dir.entry_count as usize).min(1024));
            for entry_idx in 0..dir.entry_count {
                entries.push(self.read_entry(&dir, entry_idx)?);
            }
            let mut nodes = Vec::with_capacity((dir.node_count as usize).min(1024));
            for node_idx in 0..dir.node_count {
                nodes.push(self.read_node(&dir, node_idx)?);
            }
            if nodes.last().map(|node| node.bbox) != Some(dir.bounds) {
                return Err(invalid_index("spatial page bounds disagree with root node"));
            }
            pages.push(PageSpatialIndex {
                page: dir.page,
                entries,
                nodes,
            });
        }
        if expected_cursor != self.header.body_len {
            return Err(invalid_index("spatial index contains trailing bytes"));
        }
        Ok(SpatialSidecarIndex {
            document_sha256: self.header.document_sha256,
            pages,
        })
    }

    fn read_page_dir_entry(&self, index: u32) -> Result<SpatialPageDirEntry, DocsightError> {
        let offset = self
            .header
            .page_dir_offset
            .checked_add(u64::from(index).saturating_mul(SPATIAL_PAGE_DIR_BYTES as u64))
            .ok_or_else(|| invalid_index("spatial page dir offset overflow"))?;
        let mut buf = [0_u8; SPATIAL_PAGE_DIR_BYTES];
        read_source_exact(&*self.source, offset, &mut buf)?;
        let page = read_u32_be(&buf, 0);
        let entries_offset = read_u64_be(&buf, 4);
        let entry_count = read_u32_be(&buf, 12);
        let nodes_offset = read_u64_be(&buf, 16);
        let node_count = read_u32_be(&buf, 24);
        let bounds = decode_rect(&buf[28..44])?;
        Ok(SpatialPageDirEntry {
            page,
            entries_offset,
            entry_count,
            nodes_offset,
            node_count,
            bounds,
        })
    }

    fn find_page_dir(&self, page: u32) -> Result<Option<SpatialPageDirEntry>, DocsightError> {
        let mut low = 0_u32;
        let mut high = self.header.page_count;
        while low < high {
            let mid = low + (high - low) / 2;
            let entry = self.read_page_dir_entry(mid)?;
            match entry.page.cmp(&page) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Ok(Some(entry)),
            }
        }
        Ok(None)
    }

    fn read_entry(
        &self,
        dir: &SpatialPageDirEntry,
        index: u32,
    ) -> Result<SpatialEntry, DocsightError> {
        if index >= dir.entry_count {
            return Err(invalid_index("spatial entry index out of bounds"));
        }
        let offset = dir
            .entries_offset
            .checked_add(u64::from(index).saturating_mul(SPATIAL_ENTRY_BYTES as u64))
            .ok_or_else(|| invalid_index("spatial entry offset overflow"))?;
        let end = offset
            .checked_add(SPATIAL_ENTRY_BYTES as u64)
            .ok_or_else(|| invalid_index("spatial entry end overflow"))?;
        if end > dir.nodes_offset {
            return Err(invalid_index("spatial entry exceeds section bounds"));
        }
        let mut slot = [0_u8; SPATIAL_ENTRY_BYTES];
        read_source_exact(&*self.source, offset, &mut slot)?;
        let kind = SpatialEntryKind::from_byte(slot[0])?;
        let id_len = usize::from(slot[1]);
        if id_len == 0 || id_len > MAX_OBJECT_ID_BYTES {
            return Err(invalid_index("spatial entry object id length is invalid"));
        }
        if slot[2 + id_len..2 + MAX_OBJECT_ID_BYTES]
            .iter()
            .any(|&byte| byte != 0)
        {
            return Err(invalid_index("spatial entry object id padding is non-zero"));
        }
        let id_text = std::str::from_utf8(&slot[2..2 + id_len])
            .map_err(|_| invalid_index("spatial entry object id is not UTF-8"))?;
        let object_id = ObjectId::from_raw(id_text)
            .map_err(|_| invalid_index("spatial entry object id is invalid"))?;
        let source_index = read_u32_be(&slot, 2 + MAX_OBJECT_ID_BYTES);
        let bbox = decode_rect(&slot[6 + MAX_OBJECT_ID_BYTES..22 + MAX_OBJECT_ID_BYTES])?;
        Ok(SpatialEntry {
            kind,
            object_id,
            source_index,
            bbox,
        })
    }

    fn read_node(&self, dir: &SpatialPageDirEntry, index: u32) -> Result<RTreeNode, DocsightError> {
        if index >= dir.node_count {
            return Err(invalid_index("spatial node index out of bounds"));
        }
        let offset = dir
            .nodes_offset
            .checked_add(u64::from(index).saturating_mul(SPATIAL_NODE_BYTES as u64))
            .ok_or_else(|| invalid_index("spatial node offset overflow"))?;
        let end = offset
            .checked_add(SPATIAL_NODE_BYTES as u64)
            .ok_or_else(|| invalid_index("spatial node end overflow"))?;
        if end > self.header.body_len {
            return Err(invalid_index("spatial node exceeds body bounds"));
        }
        let mut slot = [0_u8; SPATIAL_NODE_BYTES];
        read_source_exact(&*self.source, offset, &mut slot)?;
        let bbox = decode_rect(&slot[0..16])?;
        let tag = slot[16];
        let start = read_u32_be(&slot, 17);
        let len = u16::from_be_bytes([slot[21], slot[22]]);
        if len == 0 {
            return Err(invalid_index("spatial tree node has zero children"));
        }
        let child_end = start
            .checked_add(u32::from(len))
            .ok_or_else(|| invalid_index("spatial node range overflow"))?;
        let children = match tag {
            0 => {
                if child_end > dir.entry_count {
                    return Err(invalid_index("spatial leaf exceeds entries"));
                }
                RTreeChildren::Leaf { start, len }
            }
            1 => {
                if child_end > index {
                    return Err(invalid_index("spatial internal node child out of order"));
                }
                RTreeChildren::Internal { start, len }
            }
            _ => return Err(invalid_index("spatial node tag is invalid")),
        };
        Ok(RTreeNode { bbox, children })
    }
}

fn parse_spatial_header(source: &dyn ByteSource) -> Result<SpatialHeader, DocsightError> {
    let min_len = (SPATIAL_HEADER_BYTES + CHECKSUM_BYTES) as u64;
    if source.len() < min_len {
        return Err(invalid_index("sidecar index is truncated"));
    }
    let mut buf = [0_u8; SPATIAL_HEADER_BYTES];
    read_source_exact(source, 0, &mut buf)?;
    if buf[0..4] != SPATIAL_INDEX_MAGIC {
        return Err(invalid_index("sidecar index magic mismatch"));
    }
    let version = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if version != SPATIAL_INDEX_VERSION {
        return Err(invalid_index("sidecar index version mismatch"));
    }
    let mut document_sha256 = [0_u8; 32];
    document_sha256.copy_from_slice(&buf[8..40]);
    let page_count = read_u32_be(&buf, 40);
    let page_dir_offset = read_u64_be(&buf, 44);
    let body_len = read_u64_be(&buf, 52);

    if body_len
        .checked_add(CHECKSUM_BYTES as u64)
        .is_none_or(|total| total != source.len())
    {
        return Err(invalid_index(
            "spatial sidecar index length disagrees with header",
        ));
    }
    let dir_end = page_dir_offset
        .checked_add(u64::from(page_count).saturating_mul(SPATIAL_PAGE_DIR_BYTES as u64))
        .ok_or_else(|| invalid_index("spatial page directory overflow"))?;
    if page_dir_offset != SPATIAL_HEADER_BYTES as u64 || dir_end > body_len {
        return Err(invalid_index(
            "spatial sidecar index section offsets are invalid",
        ));
    }
    Ok(SpatialHeader {
        document_sha256,
        page_count,
        page_dir_offset,
        body_len,
    })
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

fn sort_owned_spatial_results(results: &mut [SpatialEntry]) {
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

fn write_rect_to(out: &mut HashingBinWriter<impl Write>, rect: Rect) -> Result<(), DocsightError> {
    out.write_all(&rect.x0.to_be_bytes())?;
    out.write_all(&rect.y0.to_be_bytes())?;
    out.write_all(&rect.x1.to_be_bytes())?;
    out.write_all(&rect.y1.to_be_bytes())
}

fn decode_rect(bytes: &[u8]) -> Result<Rect, DocsightError> {
    if bytes.len() != 16 {
        return Err(invalid_index("spatial index rectangle length is invalid"));
    }
    let rect = Rect {
        x0: f32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        y0: f32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        x1: f32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        y1: f32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
    };
    if !is_valid_bbox(rect) {
        return Err(invalid_index("spatial index rectangle is invalid"));
    }
    Ok(rect)
}

fn checked_u32(value: usize, label: &str) -> Result<u32, DocsightError> {
    u32::try_from(value).map_err(|_| DocsightError::ResourceLimit {
        resource: label.to_owned(),
        limit: u64::from(u32::MAX),
    })
}

fn encoded_postings_len(postings: &[u32]) -> Result<u64, DocsightError> {
    let _ = checked_u32(postings.len(), "search index postings")?;
    let mut len = 4_u64;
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
        len = len
            .checked_add(varint_u32_len(delta))
            .ok_or_else(|| invalid_index("search postings length overflow"))?;
        prev = doc_index;
    }
    Ok(len)
}

fn write_postings_to(
    out: &mut HashingBinWriter<impl Write>,
    postings: &[u32],
) -> Result<(), DocsightError> {
    let count = checked_u32(postings.len(), "search index postings")?;
    out.write_all(&count.to_be_bytes())?;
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
        write_varint_u32_to(out, delta)?;
        prev = doc_index;
    }
    Ok(())
}

fn varint_u32_len(mut value: u32) -> u64 {
    let mut count = 1_u64;
    while value >= 0x80 {
        value >>= 7;
        count += 1;
    }
    count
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

fn write_varint_u32_to(
    out: &mut HashingBinWriter<impl Write>,
    mut value: u32,
) -> Result<(), DocsightError> {
    let mut encoded = [0_u8; 5];
    let mut len = 0_usize;
    while value >= 0x80 {
        encoded[len] = ((value as u8) & 0x7f) | 0x80;
        len += 1;
        value >>= 7;
    }
    encoded[len] = value as u8;
    len += 1;
    out.write_all(&encoded[..len])
}

fn verify_source_checksum(source: &dyn ByteSource, body_len: u64) -> Result<(), DocsightError> {
    let expected_end = body_len
        .checked_add(CHECKSUM_BYTES as u64)
        .ok_or_else(|| invalid_index("sidecar index length overflow"))?;
    if source.len() != expected_end {
        return Err(invalid_index("sidecar index length mismatch"));
    }
    let mut stored = [0_u8; CHECKSUM_BYTES];
    read_source_exact(source, body_len, &mut stored)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; DEFAULT_IO_WINDOW_BYTES];
    let mut offset = 0_u64;
    while offset < body_len {
        let wanted = usize::try_from((body_len - offset).min(buf.len() as u64))
            .map_err(|_| invalid_index("sidecar checksum chunk overflow"))?;
        let read = loop {
            match source.read_at(offset, &mut buf[..wanted]) {
                Ok(n) => break n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(DocsightError::VerificationFailed {
                        message: format!("failed to read sidecar index: {error}"),
                    });
                }
            }
        };
        if read == 0 {
            return Err(invalid_index("sidecar index ended unexpectedly"));
        }
        hasher.update(&buf[..read]);
        offset = offset
            .checked_add(read as u64)
            .ok_or_else(|| invalid_index("sidecar checksum offset overflow"))?;
    }
    let computed = hasher.finalize();
    if stored.as_slice() != computed.as_slice() {
        return Err(invalid_index("sidecar index checksum mismatch"));
    }
    Ok(())
}

fn read_source_exact(
    source: &dyn ByteSource,
    offset: u64,
    out: &mut [u8],
) -> Result<(), DocsightError> {
    source
        .read_exact_at(offset, out)
        .map_err(|_| invalid_index("sidecar index ended unexpectedly"))
}

fn read_u32_be(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_u64_be(bytes: &[u8], offset: usize) -> u64 {
    u64::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

struct HashingBinWriter<W> {
    inner: W,
    hasher: Sha256,
    written: u64,
}

impl<W: Write> HashingBinWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            written: 0,
        }
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), DocsightError> {
        self.inner
            .write_all(bytes)
            .map_err(|error| DocsightError::BackendFailure {
                backend: "sidecar-index".to_owned(),
                message: format!("failed to write sidecar index: {error}"),
            })?;
        self.hasher.update(bytes);
        self.written = self
            .written
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| invalid_index("sidecar index byte count overflow"))?;
        Ok(())
    }

    fn finish_with_checksum(mut self) -> Result<u64, DocsightError> {
        let digest = self.hasher.finalize();
        self.inner
            .write_all(&digest)
            .map_err(|error| DocsightError::BackendFailure {
                backend: "sidecar-index".to_owned(),
                message: format!("failed to write sidecar checksum: {error}"),
            })?;
        self.written
            .checked_add(CHECKSUM_BYTES as u64)
            .ok_or_else(|| invalid_index("sidecar index byte count overflow"))
    }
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

    fn read_u8(&mut self) -> Result<u8, DocsightError> {
        let end = self
            .cursor
            .checked_add(1)
            .ok_or_else(|| invalid_index("sidecar index offset overflow"))?;
        let byte = *self
            .bytes
            .get(self.cursor)
            .ok_or_else(|| invalid_index("sidecar index ended unexpectedly"))?;
        self.cursor = end;
        Ok(byte)
    }

    fn read_u32(&mut self) -> Result<u32, DocsightError> {
        let end = self
            .cursor
            .checked_add(4)
            .ok_or_else(|| invalid_index("sidecar index offset overflow"))?;
        let slice = self
            .bytes
            .get(self.cursor..end)
            .ok_or_else(|| invalid_index("sidecar index ended unexpectedly"))?;
        self.cursor = end;
        Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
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
