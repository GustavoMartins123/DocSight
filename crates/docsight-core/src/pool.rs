use crate::DocsightError;
use crate::io::read_file_at;
use crate::pressure::{EvictionParticipant, MemoryCoordinator, PressureProbe};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const DEFAULT_SEGMENT_BYTES: usize = 64 * 1024;
const MIN_BUCKET_BYTES: usize = 4096;

#[derive(Default)]
struct PoolState {
    buckets: BTreeMap<usize, Vec<Vec<u8>>>,
    resident_bytes: usize,
}

struct BufPoolInner {
    state: Mutex<PoolState>,
}

#[derive(Clone)]
pub struct BufPool {
    inner: Arc<BufPoolInner>,
}

impl Default for BufPool {
    fn default() -> Self {
        Self::new()
    }
}

impl BufPool {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(BufPoolInner {
                state: Mutex::new(PoolState::default()),
            }),
        }
    }

    pub fn acquire(&self, min_capacity: usize) -> PooledBuf {
        let bucket = bucket_size(min_capacity);
        let reused = self.take_bucket(bucket);
        let buf = reused.unwrap_or_else(|| Vec::with_capacity(bucket));
        PooledBuf {
            inner: Arc::clone(&self.inner),
            buf,
        }
    }

    pub fn try_acquire(&self, min_capacity: usize) -> Result<PooledBuf, DocsightError> {
        let bucket = bucket_size(min_capacity);
        if let Some(buf) = self.take_bucket(bucket) {
            return Ok(PooledBuf {
                inner: Arc::clone(&self.inner),
                buf,
            });
        }
        let mut buf = Vec::new();
        buf.try_reserve_exact(bucket)
            .map_err(|_| DocsightError::ResourceLimit {
                resource: "pooled buffer allocation".to_owned(),
                limit: bucket as u64,
            })?;
        Ok(PooledBuf {
            inner: Arc::clone(&self.inner),
            buf,
        })
    }

    pub fn acquire_zeroed(&self, len: usize) -> PooledBuf {
        let mut buf = self.acquire(len);
        buf.resize(len, 0);
        buf
    }

    pub fn resident_bytes(&self) -> usize {
        self.inner
            .state
            .lock()
            .map(|state| state.resident_bytes)
            .unwrap_or(0)
    }

    pub fn idle_count(&self) -> usize {
        self.inner
            .state
            .lock()
            .map(|state| state.buckets.values().map(Vec::len).sum())
            .unwrap_or(0)
    }

    pub fn trim_to_bytes(&self, target_bytes: usize) -> usize {
        let Ok(mut state) = self.inner.state.lock() else {
            return 0;
        };
        let mut freed = 0_usize;
        while state.resident_bytes > target_bytes {
            let Some((&largest_key, list)) = state.buckets.iter_mut().next_back() else {
                break;
            };
            let dropped = list.pop();
            let remove_bucket = list.is_empty();
            let Some(dropped) = dropped else {
                if remove_bucket {
                    state.buckets.remove(&largest_key);
                }
                continue;
            };
            if remove_bucket {
                state.buckets.remove(&largest_key);
            }
            let cap = dropped.capacity();
            state.resident_bytes = state.resident_bytes.saturating_sub(cap);
            freed = freed.saturating_add(cap);
            drop(dropped);
        }
        freed
    }

    pub fn clear(&self) -> usize {
        self.trim_to_bytes(0)
    }

    fn take_bucket(&self, min_capacity: usize) -> Option<Vec<u8>> {
        let mut state = self.inner.state.lock().ok()?;
        let max_capacity = min_capacity.saturating_mul(2);
        let chosen_key = state
            .buckets
            .range(min_capacity..=max_capacity)
            .find_map(|(&cap, list)| (!list.is_empty()).then_some(cap))?;
        let list = state.buckets.get_mut(&chosen_key)?;
        let mut buf = list.pop()?;
        let cap = buf.capacity();
        if list.is_empty() {
            state.buckets.remove(&chosen_key);
        }
        state.resident_bytes = state.resident_bytes.saturating_sub(cap);
        buf.clear();
        Some(buf)
    }
}

impl EvictionParticipant for BufPool {
    fn resident_bytes(&self) -> usize {
        BufPool::resident_bytes(self)
    }

    fn trim_to_fraction(&self, retain_fraction: f64) -> usize {
        let current = BufPool::resident_bytes(self);
        let fraction = retain_fraction.clamp(0.0, 1.0);
        let target = ((current as f64) * fraction).floor() as usize;
        self.trim_to_bytes(target)
    }
}

fn bucket_size(min_capacity: usize) -> usize {
    if min_capacity <= MIN_BUCKET_BYTES {
        return MIN_BUCKET_BYTES;
    }
    min_capacity
        .checked_next_power_of_two()
        .unwrap_or(min_capacity)
}

pub struct PooledBuf {
    inner: Arc<BufPoolInner>,
    buf: Vec<u8>,
}

impl PooledBuf {
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    pub fn clear(&mut self) {
        self.buf.clear();
    }

    pub fn resize(&mut self, new_len: usize, value: u8) {
        self.buf.resize(new_len, value);
    }

    pub fn truncate(&mut self, len: usize) {
        self.buf.truncate(len);
    }

    pub fn extend_from_slice(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.buf
    }
}

impl Deref for PooledBuf {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.buf
    }
}

impl DerefMut for PooledBuf {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.buf
    }
}

impl AsRef<[u8]> for PooledBuf {
    fn as_ref(&self) -> &[u8] {
        &self.buf
    }
}

impl AsMut<[u8]> for PooledBuf {
    fn as_mut(&mut self) -> &mut [u8] {
        &mut self.buf
    }
}

impl Write for PooledBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for PooledBuf {
    fn drop(&mut self) {
        let mut buf = std::mem::take(&mut self.buf);
        let cap = buf.capacity();
        if cap == 0 {
            return;
        }
        buf.clear();
        if let Ok(mut state) = self.inner.state.lock() {
            state.resident_bytes = state.resident_bytes.saturating_add(cap);
            state.buckets.entry(cap).or_default().push(buf);
        }
    }
}

pub struct SegmentedBuf {
    pool: BufPool,
    segment_bytes: usize,
    segments: Vec<PooledBuf>,
    total_len: usize,
}

impl SegmentedBuf {
    pub fn new(pool: BufPool) -> Self {
        Self {
            pool,
            segment_bytes: DEFAULT_SEGMENT_BYTES,
            segments: Vec::new(),
            total_len: 0,
        }
    }

    pub fn with_segment_bytes(pool: BufPool, segment_bytes: usize) -> Result<Self, DocsightError> {
        if segment_bytes == 0 {
            return Err(DocsightError::InvalidArgument {
                message: "segment size must be at least 1 byte".to_owned(),
            });
        }
        Ok(Self {
            pool,
            segment_bytes,
            segments: Vec::new(),
            total_len: 0,
        })
    }

    pub fn pool(&self) -> &BufPool {
        &self.pool
    }

    pub fn segment_bytes(&self) -> usize {
        self.segment_bytes
    }

    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    pub fn len(&self) -> usize {
        self.total_len
    }

    pub fn is_empty(&self) -> bool {
        self.total_len == 0
    }

    pub fn clear(&mut self) {
        self.segments.clear();
        self.total_len = 0;
    }

    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> usize {
        if buf.is_empty() {
            return 0;
        }
        let Ok(mut pos) = usize::try_from(offset) else {
            return 0;
        };
        if pos >= self.total_len {
            return 0;
        }
        let mut copied = 0_usize;
        let mut seg_idx = pos / self.segment_bytes;
        let mut in_seg = pos % self.segment_bytes;
        while copied < buf.len() && pos < self.total_len {
            let Some(segment) = self.segments.get(seg_idx) else {
                break;
            };
            let Some(avail) = segment.get(in_seg..) else {
                break;
            };
            let take = avail.len().min(buf.len() - copied);
            buf[copied..copied + take].copy_from_slice(&avail[..take]);
            copied += take;
            pos += take;
            seg_idx += 1;
            in_seg = 0;
        }
        copied
    }

    pub fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let read = self.read_at(offset, buf);
        if read != buf.len() {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        Ok(())
    }

    pub fn copy_to<W: Write>(&self, writer: &mut W) -> io::Result<u64> {
        let mut written = 0_u64;
        for segment in &self.segments {
            writer.write_all(segment.as_slice())?;
            written = written
                .checked_add(u64::try_from(segment.len()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "segment byte count overflowed")
                })?)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "written byte count overflowed")
                })?;
        }
        Ok(written)
    }

    pub fn to_vec(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.total_len);
        for segment in &self.segments {
            out.extend_from_slice(segment.as_slice());
        }
        out
    }

    pub fn write_checked(&mut self, bytes: &[u8]) -> Result<usize, DocsightError> {
        let next_len = self.total_len.checked_add(bytes.len()).ok_or_else(|| {
            DocsightError::ResourceLimit {
                resource: "segmented buffer bytes".to_owned(),
                limit: usize::MAX as u64,
            }
        })?;
        let orig_segments = self.segments.len();
        let orig_last_len = self.segments.last().map_or(0, PooledBuf::len);
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let needs_new = self
                .segments
                .last()
                .is_none_or(|segment| segment.len() >= self.segment_bytes);
            if needs_new {
                let segment = match self.pool.try_acquire(self.segment_bytes) {
                    Ok(segment) => segment,
                    Err(error) => {
                        self.rollback_write(orig_segments, orig_last_len);
                        return Err(error);
                    }
                };
                self.segments.push(segment);
            }
            let Some(segment) = self.segments.last_mut() else {
                self.rollback_write(orig_segments, orig_last_len);
                return Err(DocsightError::BackendFailure {
                    backend: "pool".to_owned(),
                    message: "segmented buffer failed to attach acquired segment".to_owned(),
                });
            };
            let space = self.segment_bytes.saturating_sub(segment.len());
            let take = space.min(remaining.len());
            segment.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
        }
        self.total_len = next_len;
        Ok(bytes.len())
    }

    fn rollback_write(&mut self, orig_segments: usize, orig_last_len: usize) {
        self.segments.truncate(orig_segments);
        if let Some(last) = self.segments.last_mut() {
            last.truncate(orig_last_len);
        }
    }
}

impl Write for SegmentedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_checked(buf)
            .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct SpillBuffer {
    ram: SegmentedBuf,
    disk: Option<File>,
    disk_len: u64,
    spill_dir: Option<PathBuf>,
    spill_after_bytes: Option<u64>,
    coordinator: Option<Arc<MemoryCoordinator>>,
    probe: Option<Arc<dyn PressureProbe>>,
}

impl SpillBuffer {
    pub fn new(pool: BufPool) -> Self {
        Self {
            ram: SegmentedBuf::new(pool),
            disk: None,
            disk_len: 0,
            spill_dir: None,
            spill_after_bytes: None,
            coordinator: None,
            probe: None,
        }
    }

    pub fn with_options(
        pool: BufPool,
        spill_dir: Option<PathBuf>,
        spill_after_bytes: Option<u64>,
        coordinator: Option<Arc<MemoryCoordinator>>,
        probe: Option<Arc<dyn PressureProbe>>,
    ) -> Self {
        Self {
            ram: SegmentedBuf::new(pool),
            disk: None,
            disk_len: 0,
            spill_dir,
            spill_after_bytes,
            coordinator,
            probe,
        }
    }

    pub fn is_spilled(&self) -> bool {
        self.disk.is_some()
    }

    pub fn disk_bytes(&self) -> u64 {
        self.disk_len
    }

    pub fn ram_bytes(&self) -> usize {
        self.ram.len()
    }

    pub fn len(&self) -> u64 {
        self.disk_len.saturating_add(self.ram.len() as u64)
    }

    pub fn is_empty(&self) -> bool {
        self.disk_len == 0 && self.ram.is_empty()
    }

    pub fn spill_to_disk(&mut self) -> Result<(), DocsightError> {
        let pending = u64::try_from(self.ram.len()).map_err(|_| DocsightError::ResourceLimit {
            resource: "spill buffer bytes".to_owned(),
            limit: u64::MAX,
        })?;
        let next_disk_len =
            self.disk_len
                .checked_add(pending)
                .ok_or_else(|| DocsightError::ResourceLimit {
                    resource: "spill buffer bytes".to_owned(),
                    limit: u64::MAX,
                })?;
        self.ensure_disk_space(pending)?;
        let prev_disk_len = self.disk_len;
        let path_hint = self.spill_error_path();
        self.init_spill_file()?;
        let Some(file) = self.disk.as_mut() else {
            return Err(DocsightError::BackendFailure {
                backend: "pool".to_owned(),
                message: "spill file handle was not initialized".to_owned(),
            });
        };
        let write_result = file
            .seek(SeekFrom::Start(prev_disk_len))
            .and_then(|_| self.ram.copy_to(file));
        match write_result {
            Ok(_) => {
                self.disk_len = next_disk_len;
                self.ram.clear();
                Ok(())
            }
            Err(source) => {
                let _ = file.set_len(prev_disk_len);
                Err(DocsightError::Io {
                    path: path_hint,
                    source,
                })
            }
        }
    }

    pub fn write_checked(&mut self, bytes: &[u8]) -> Result<usize, DocsightError> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let incoming = u64::try_from(bytes.len()).map_err(|_| DocsightError::ResourceLimit {
            resource: "spill buffer bytes".to_owned(),
            limit: u64::MAX,
        })?;
        let _ = self
            .len()
            .checked_add(incoming)
            .ok_or_else(|| DocsightError::ResourceLimit {
                resource: "spill buffer bytes".to_owned(),
                limit: u64::MAX,
            })?;
        if self.should_spill(bytes.len()) {
            if !self.ram.is_empty() {
                self.spill_to_disk()?;
            }
            let next_disk_len = self.disk_len.checked_add(incoming).ok_or_else(|| {
                DocsightError::ResourceLimit {
                    resource: "spill buffer bytes".to_owned(),
                    limit: u64::MAX,
                }
            })?;
            self.ensure_disk_space(incoming)?;
            let prev_disk_len = self.disk_len;
            let path_hint = self.spill_error_path();
            self.init_spill_file()?;
            let Some(file) = self.disk.as_mut() else {
                return Err(DocsightError::BackendFailure {
                    backend: "pool".to_owned(),
                    message: "spill file handle was not initialized".to_owned(),
                });
            };
            let write_result = file
                .seek(SeekFrom::Start(prev_disk_len))
                .and_then(|_| file.write_all(bytes));
            match write_result {
                Ok(()) => {
                    self.disk_len = next_disk_len;
                    return Ok(bytes.len());
                }
                Err(source) => {
                    let _ = file.set_len(prev_disk_len);
                    return Err(DocsightError::Io {
                        path: path_hint,
                        source,
                    });
                }
            }
        }
        self.ram.write_checked(bytes)
    }

    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let total = self.len();
        if offset >= total {
            return Ok(0);
        }
        let mut copied = 0_usize;
        if offset < self.disk_len
            && let Some(file) = &self.disk
        {
            let disk_rem = self.disk_len - offset;
            let wanted = usize::try_from(disk_rem.min(buf.len() as u64)).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "read length exceeds usize")
            })?;
            let mut disk_pos = offset;
            while copied < wanted {
                match read_file_at(file, disk_pos, &mut buf[copied..wanted]) {
                    Ok(0) => break,
                    Ok(read) => {
                        copied += read;
                        disk_pos = disk_pos.checked_add(read as u64).ok_or_else(|| {
                            io::Error::new(io::ErrorKind::InvalidData, "spill offset overflowed")
                        })?;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
            if copied < wanted {
                return Ok(copied);
            }
        }
        if copied < buf.len() {
            let abs_pos = offset.checked_add(copied as u64).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "spill offset overflowed")
            })?;
            if abs_pos >= self.disk_len {
                let ram_offset = abs_pos - self.disk_len;
                copied += self.ram.read_at(ram_offset, &mut buf[copied..]);
            }
        }
        Ok(copied)
    }

    pub fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let read = self.read_at(offset, buf)?;
        if read != buf.len() {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        Ok(())
    }

    fn should_spill(&self, incoming_len: usize) -> bool {
        if let Some(threshold) = self.spill_after_bytes {
            let ram_after = (self.ram.len() as u64).saturating_add(incoming_len as u64);
            if ram_after > threshold {
                return true;
            }
        }
        if let Some(coordinator) = &self.coordinator
            && coordinator.should_spill()
        {
            return true;
        }
        false
    }

    fn ensure_disk_space(&self, required_bytes: u64) -> Result<(), DocsightError> {
        if required_bytes == 0 {
            return Ok(());
        }
        let target_dir = self.effective_spill_dir();
        let snapshot = if let Some(probe) = &self.probe {
            probe.disk_snapshot(&target_dir)
        } else if let Some(coordinator) = &self.coordinator {
            coordinator.disk_snapshot(&target_dir)
        } else {
            None
        };
        if let Some(disk) = snapshot
            && disk.available_bytes < required_bytes
        {
            return Err(DocsightError::ResourceLimit {
                resource: "spill disk available bytes".to_owned(),
                limit: disk.available_bytes,
            });
        }
        Ok(())
    }

    fn init_spill_file(&mut self) -> Result<(), DocsightError> {
        if self.disk.is_none() {
            let created = match &self.spill_dir {
                Some(dir) => tempfile::tempfile_in(dir),
                None => tempfile::tempfile(),
            }
            .map_err(|source| self.spill_io_error(source))?;
            self.disk = Some(created);
        }
        Ok(())
    }

    fn effective_spill_dir(&self) -> PathBuf {
        self.spill_dir.clone().unwrap_or_else(std::env::temp_dir)
    }

    fn spill_error_path(&self) -> PathBuf {
        self.spill_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("<spill-temp>"))
    }

    fn spill_io_error(&self, source: io::Error) -> DocsightError {
        DocsightError::Io {
            path: self.spill_error_path(),
            source,
        }
    }
}

impl Write for SpillBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_checked(buf).map_err(|error| match error {
            DocsightError::Io { source, .. } => source,
            DocsightError::ResourceLimit { .. } => {
                io::Error::new(io::ErrorKind::StorageFull, error)
            }
            other => io::Error::other(other),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = &mut self.disk {
            file.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{BufPool, DEFAULT_SEGMENT_BYTES, SegmentedBuf, SpillBuffer};
    use crate::DocsightError;
    use crate::pressure::{
        DiskSpaceSnapshot, MemoryCoordinator, PressureLevel, PressureProbe, SystemMemorySnapshot,
    };
    use std::io::Write;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    struct ToggleProbe {
        pressured: AtomicBool,
        disk_avail: u64,
    }

    impl PressureProbe for ToggleProbe {
        fn memory_snapshot(&self) -> Option<SystemMemorySnapshot> {
            let pressured = self.pressured.load(Ordering::Acquire);
            Some(SystemMemorySnapshot {
                total_bytes: 1_000,
                available_bytes: if pressured { 50 } else { 800 },
                process_rss_bytes: Some(100),
                cgroup_limit_bytes: None,
                cgroup_current_bytes: None,
                psi_some_avg10_millipct: None,
            })
        }

        fn disk_snapshot(&self, _path: &Path) -> Option<DiskSpaceSnapshot> {
            Some(DiskSpaceSnapshot {
                available_bytes: self.disk_avail,
                total_bytes: 1_000_000,
            })
        }
    }

    #[test]
    fn pool_reuses_buffers_and_trims_deterministically() {
        let pool = BufPool::new();
        assert_eq!(pool.resident_bytes(), 0);

        let mut first = pool.acquire(10_000);
        let cap = first.capacity();
        assert!(cap >= 10_000);
        first.extend_from_slice(b"hello");
        assert_eq!(&*first, b"hello");
        drop(first);

        assert_eq!(pool.idle_count(), 1);
        assert_eq!(pool.resident_bytes(), cap);

        let second = pool.acquire(10_000);
        assert!(second.is_empty());
        assert_eq!(second.capacity(), cap);
        assert_eq!(pool.idle_count(), 0);

        let big = pool.acquire(128 * 1024);
        let big_cap = big.capacity();
        drop(second);
        drop(big);
        assert_eq!(pool.resident_bytes(), cap + big_cap);

        let freed = pool.trim_to_bytes(cap);
        assert_eq!(freed, big_cap);
        assert_eq!(pool.resident_bytes(), cap);
        assert_eq!(pool.clear(), cap);
        assert_eq!(pool.resident_bytes(), 0);
    }

    #[test]
    fn segmented_buf_reads_across_segments_and_returns_memory_on_drop()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = BufPool::new();
        let mut seg = SegmentedBuf::with_segment_bytes(pool.clone(), 4096)?;
        let pattern: Vec<u8> = (0..10_500_usize).map(|i| (i % 251) as u8).collect();
        seg.write_all(&pattern)?;
        assert_eq!(seg.len(), pattern.len());
        assert_eq!(seg.segment_count(), 3);

        let mut window = vec![0_u8; 5_000];
        seg.read_exact_at(3_000, &mut window)?;
        assert_eq!(window.as_slice(), &pattern[3_000..8_000]);

        seg.clear();
        assert!(pool.resident_bytes() >= 3 * 4096);
        const { assert!(DEFAULT_SEGMENT_BYTES >= 4096) };
        assert!(SegmentedBuf::with_segment_bytes(pool, 0).is_err());
        Ok(())
    }

    #[test]
    fn spill_buffer_reads_across_disk_and_ram_boundary_and_cleans_up()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let pool = BufPool::new();
        let probe = Arc::new(ToggleProbe {
            pressured: AtomicBool::new(false),
            disk_avail: 500_000,
        });
        let coordinator = Arc::new(MemoryCoordinator::with_refresh_interval(
            Arc::clone(&probe) as Arc<dyn PressureProbe>,
            Duration::ZERO,
        ));
        let mut spill = SpillBuffer::with_options(
            pool.clone(),
            Some(dir.path().to_path_buf()),
            None,
            Some(Arc::clone(&coordinator)),
            None,
        );

        let part1: Vec<u8> = (0..70_000_usize).map(|i| (i % 241) as u8).collect();
        spill.write_all(&part1)?;
        assert!(!spill.is_spilled());
        assert_eq!(spill.ram_bytes(), part1.len());
        assert_eq!(spill.disk_bytes(), 0);

        probe.pressured.store(true, Ordering::Release);
        assert_eq!(coordinator.refresh_and_enforce(), PressureLevel::Critical);
        let part2: Vec<u8> = (0..20_000_usize).map(|i| ((i * 7) % 239) as u8).collect();
        spill.write_all(&part2)?;
        assert!(spill.is_spilled());
        assert_eq!(spill.disk_bytes(), (part1.len() + part2.len()) as u64);
        assert_eq!(spill.ram_bytes(), 0);

        probe.pressured.store(false, Ordering::Release);
        assert_eq!(coordinator.refresh_and_enforce(), PressureLevel::Normal);
        let part3: Vec<u8> = (0..10_000_usize).map(|i| ((i * 13) % 233) as u8).collect();
        spill.write_all(&part3)?;
        assert_eq!(spill.ram_bytes(), part3.len());
        assert_eq!(spill.disk_bytes(), (part1.len() + part2.len()) as u64);

        let mut expected = Vec::with_capacity(part1.len() + part2.len() + part3.len());
        expected.extend_from_slice(&part1);
        expected.extend_from_slice(&part2);
        expected.extend_from_slice(&part3);

        let mut cross = vec![0_u8; 15_000];
        spill.read_exact_at(80_000, &mut cross)?;
        assert_eq!(cross.as_slice(), &expected[80_000..95_000]);
        drop(spill);
        assert!(std::fs::read_dir(dir.path())?.next().is_none());
        Ok(())
    }

    #[test]
    fn spill_buffer_fails_closed_when_disk_space_is_insufficient()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let probe = Arc::new(ToggleProbe {
            pressured: AtomicBool::new(true),
            disk_avail: 16,
        });
        let mut spill = SpillBuffer::with_options(
            BufPool::new(),
            Some(dir.path().to_path_buf()),
            Some(8),
            None,
            Some(probe),
        );
        let error = spill.write_checked(&[7_u8; 64]);
        assert!(matches!(error, Err(DocsightError::ResourceLimit { .. })));
        assert!(!spill.is_spilled());
        Ok(())
    }

    #[test]
    fn spill_and_segmented_buffers_preserve_state_on_write_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let probe = Arc::new(ToggleProbe {
            pressured: AtomicBool::new(false),
            disk_avail: 40,
        });
        let mut spill = SpillBuffer::with_options(
            BufPool::new(),
            Some(dir.path().to_path_buf()),
            Some(32),
            None,
            Some(probe),
        );
        spill.write_checked(&[3_u8; 32])?;
        spill.spill_to_disk()?;
        assert!(spill.is_spilled());
        assert_eq!(spill.disk_bytes(), 32);

        let err = spill.write_checked(&[9_u8; 64]);
        assert!(matches!(err, Err(DocsightError::ResourceLimit { .. })));
        assert!(spill.is_spilled());
        assert_eq!(spill.disk_bytes(), 32);
        let mut preserved = [0_u8; 32];
        spill.read_exact_at(0, &mut preserved)?;
        assert_eq!(preserved, [3_u8; 32]);

        let pool = BufPool::new();
        let mut seg = SegmentedBuf::with_segment_bytes(pool.clone(), 4096)?;
        seg.write_checked(b"abcd")?;
        let mut grown = pool.acquire(4096);
        grown.extend_from_slice(&[1_u8; 10_000]);
        let grown_cap = grown.capacity();
        drop(grown);
        let reused = pool.acquire(9_000);
        assert!(reused.capacity() >= 9_000 && reused.capacity() <= grown_cap.saturating_mul(2));
        if let Some(last) = seg.segments.last_mut() {
            last.extend_from_slice(b"ef");
        }
        seg.rollback_write(seg.segment_count(), 4);
        assert_eq!(seg.len(), 4);
        assert_eq!(seg.to_vec(), b"abcd");
        Ok(())
    }
}
