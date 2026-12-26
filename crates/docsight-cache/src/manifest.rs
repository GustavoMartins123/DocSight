use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const MANIFEST_MAGIC: [u8; 4] = *b"DSIM";
const MANIFEST_VERSION: u32 = 1;
const HEADER_BYTES: usize = 4 + 4 + 8 + 8;
const RECORD_BYTES: usize = 32 + 8 + 8;
const CHECKSUM_BYTES: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ManifestEntry {
    pub size_bytes: u64,
    pub access_seq: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct CacheManifest {
    next_access_seq: u64,
    entries: BTreeMap<[u8; 32], ManifestEntry>,
    by_access: BTreeSet<(u64, [u8; 32])>,
    total_bytes: u64,
}

impl CacheManifest {
    pub(crate) fn from_records(records: Vec<([u8; 32], u64)>) -> Self {
        let mut manifest = Self::default();
        for (digest, size_bytes) in records {
            manifest.upsert(digest, size_bytes);
        }
        manifest
    }

    pub(crate) fn upsert(&mut self, digest: [u8; 32], size_bytes: u64) {
        self.next_access_seq = self.next_access_seq.saturating_add(1);
        let access_seq = self.next_access_seq;
        if let Some(previous) = self.entries.insert(
            digest,
            ManifestEntry {
                size_bytes,
                access_seq,
            },
        ) {
            self.by_access.remove(&(previous.access_seq, digest));
            self.total_bytes = self.total_bytes.saturating_sub(previous.size_bytes);
        }
        self.by_access.insert((access_seq, digest));
        self.total_bytes = self.total_bytes.saturating_add(size_bytes);
    }

    pub(crate) fn touch(&mut self, digest: [u8; 32]) -> (bool, bool) {
        let Some(entry) = self.entries.get_mut(&digest) else {
            return (false, false);
        };
        if self
            .by_access
            .last()
            .is_some_and(|&(_, last_digest)| last_digest == digest)
        {
            return (true, false);
        }
        let old_seq = entry.access_seq;
        self.next_access_seq = self.next_access_seq.saturating_add(1);
        let new_seq = self.next_access_seq;
        entry.access_seq = new_seq;
        self.by_access.remove(&(old_seq, digest));
        self.by_access.insert((new_seq, digest));
        (true, true)
    }

    pub(crate) fn remove(&mut self, digest: &[u8; 32]) -> Option<ManifestEntry> {
        let removed = self.entries.remove(digest)?;
        self.by_access.remove(&(removed.access_seq, *digest));
        self.total_bytes = self.total_bytes.saturating_sub(removed.size_bytes);
        Some(removed)
    }

    pub(crate) fn drain_over_limit(&mut self, max_bytes: u64, max_entries: u64) -> Vec<[u8; 32]> {
        let mut evicted = Vec::new();
        while self.total_bytes > max_bytes || self.entries.len() as u64 > max_entries {
            let Some(&(_, digest)) = self.by_access.iter().next() else {
                break;
            };
            self.remove(&digest);
            evicted.push(digest);
        }
        evicted
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out =
            Vec::with_capacity(HEADER_BYTES + self.entries.len() * RECORD_BYTES + CHECKSUM_BYTES);
        out.extend_from_slice(&MANIFEST_MAGIC);
        out.extend_from_slice(&MANIFEST_VERSION.to_be_bytes());
        out.extend_from_slice(&self.next_access_seq.to_be_bytes());
        out.extend_from_slice(&(self.entries.len() as u64).to_be_bytes());
        for (digest, entry) in &self.entries {
            out.extend_from_slice(digest);
            out.extend_from_slice(&entry.size_bytes.to_be_bytes());
            out.extend_from_slice(&entry.access_seq.to_be_bytes());
        }
        let checksum = Sha256::digest(&out);
        out.extend_from_slice(&checksum);
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < HEADER_BYTES + CHECKSUM_BYTES {
            return None;
        }
        if bytes[..4] != MANIFEST_MAGIC {
            return None;
        }
        let version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != MANIFEST_VERSION {
            return None;
        }
        let split = bytes.len() - CHECKSUM_BYTES;
        let body = &bytes[..split];
        let checksum = &bytes[split..];
        if checksum != Sha256::digest(body).as_slice() {
            return None;
        }
        let next_access_seq = u64::from_be_bytes([
            body[8], body[9], body[10], body[11], body[12], body[13], body[14], body[15],
        ]);
        let count = u64::from_be_bytes([
            body[16], body[17], body[18], body[19], body[20], body[21], body[22], body[23],
        ]);
        let count_usize = usize::try_from(count).ok()?;
        let expected_body = count_usize
            .checked_mul(RECORD_BYTES)?
            .checked_add(HEADER_BYTES)?;
        if body.len() != expected_body {
            return None;
        }
        let mut entries = BTreeMap::new();
        let mut by_access = BTreeSet::new();
        let mut total_bytes = 0_u64;
        let mut previous: Option<[u8; 32]> = None;
        let mut cursor = HEADER_BYTES;
        for _ in 0..count_usize {
            let mut digest = [0_u8; 32];
            digest.copy_from_slice(&body[cursor..cursor + 32]);
            if previous.is_some_and(|prev| digest <= prev) {
                return None;
            }
            previous = Some(digest);
            let size_bytes = u64::from_be_bytes([
                body[cursor + 32],
                body[cursor + 33],
                body[cursor + 34],
                body[cursor + 35],
                body[cursor + 36],
                body[cursor + 37],
                body[cursor + 38],
                body[cursor + 39],
            ]);
            let access_seq = u64::from_be_bytes([
                body[cursor + 40],
                body[cursor + 41],
                body[cursor + 42],
                body[cursor + 43],
                body[cursor + 44],
                body[cursor + 45],
                body[cursor + 46],
                body[cursor + 47],
            ]);
            if access_seq > next_access_seq {
                return None;
            }
            if !by_access.insert((access_seq, digest)) {
                return None;
            }
            total_bytes = total_bytes.checked_add(size_bytes)?;
            entries.insert(
                digest,
                ManifestEntry {
                    size_bytes,
                    access_seq,
                },
            );
            cursor += RECORD_BYTES;
        }
        Some(Self {
            next_access_seq,
            entries,
            by_access,
            total_bytes,
        })
    }

    pub(crate) fn entry_count(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn total_bytes(&self) -> u64 {
        self.total_bytes
    }
}
