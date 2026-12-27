use crate::entry::HashingWriter;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};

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
    pub(crate) fn from_records(records: impl IntoIterator<Item = ([u8; 32], u64)>) -> Self {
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

    pub(crate) fn pop_oldest(&mut self) -> Option<([u8; 32], u64)> {
        let &(_, digest) = self.by_access.iter().next()?;
        let removed = self.remove(&digest)?;
        Some((digest, removed.size_bytes))
    }

    pub(crate) fn drain_over_limit(
        &mut self,
        max_bytes: Option<u64>,
        max_entries: Option<u64>,
    ) -> Vec<[u8; 32]> {
        let mut evicted = Vec::new();
        while max_bytes.is_some_and(|cap| self.total_bytes > cap)
            || max_entries.is_some_and(|cap| self.entries.len() as u64 > cap)
        {
            let Some((digest, _)) = self.pop_oldest() else {
                break;
            };
            evicted.push(digest);
        }
        evicted
    }

    pub(crate) fn encode_to<W: Write>(&self, writer: W) -> io::Result<()> {
        let mut out = HashingWriter::new(writer);
        out.write_all(&MANIFEST_MAGIC)?;
        out.write_all(&MANIFEST_VERSION.to_be_bytes())?;
        out.write_all(&self.next_access_seq.to_be_bytes())?;
        out.write_all(&(self.entries.len() as u64).to_be_bytes())?;
        for (digest, entry) in &self.entries {
            out.write_all(digest)?;
            out.write_all(&entry.size_bytes.to_be_bytes())?;
            out.write_all(&entry.access_seq.to_be_bytes())?;
        }
        let (mut writer, checksum, _) = out.finish();
        writer.write_all(&checksum)?;
        writer.flush()
    }

    pub(crate) fn decode_from_reader<R: Read>(mut reader: R, file_len: u64) -> Option<Self> {
        let min_len = (HEADER_BYTES + CHECKSUM_BYTES) as u64;
        if file_len < min_len {
            return None;
        }
        let mut header = [0_u8; HEADER_BYTES];
        reader.read_exact(&mut header).ok()?;
        if header[..4] != MANIFEST_MAGIC {
            return None;
        }
        let version = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        if version != MANIFEST_VERSION {
            return None;
        }
        let next_access_seq = u64::from_be_bytes([
            header[8], header[9], header[10], header[11], header[12], header[13], header[14],
            header[15],
        ]);
        let count = u64::from_be_bytes([
            header[16], header[17], header[18], header[19], header[20], header[21], header[22],
            header[23],
        ]);
        let expected_len = count
            .checked_mul(RECORD_BYTES as u64)?
            .checked_add(HEADER_BYTES as u64)?
            .checked_add(CHECKSUM_BYTES as u64)?;
        if file_len != expected_len {
            return None;
        }

        let mut hasher = Sha256::new();
        hasher.update(header);
        let mut entries = BTreeMap::new();
        let mut by_access = BTreeSet::new();
        let mut total_bytes = 0_u64;
        let mut previous: Option<[u8; 32]> = None;
        let mut record = [0_u8; RECORD_BYTES];
        for _ in 0..count {
            reader.read_exact(&mut record).ok()?;
            hasher.update(record);
            let mut digest = [0_u8; 32];
            digest.copy_from_slice(&record[..32]);
            if previous.is_some_and(|prev| digest <= prev) {
                return None;
            }
            previous = Some(digest);
            let size_bytes = u64::from_be_bytes([
                record[32], record[33], record[34], record[35], record[36], record[37], record[38],
                record[39],
            ]);
            let access_seq = u64::from_be_bytes([
                record[40], record[41], record[42], record[43], record[44], record[45], record[46],
                record[47],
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
        }
        let mut stored_checksum = [0_u8; CHECKSUM_BYTES];
        reader.read_exact(&mut stored_checksum).ok()?;
        let mut extra = [0_u8; 1];
        if reader.read(&mut extra).ok()? != 0 {
            return None;
        }
        if stored_checksum.as_slice() != hasher.finalize().as_slice() {
            return None;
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
