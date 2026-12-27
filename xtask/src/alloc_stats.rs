use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AllocSnapshot {
    pub alloc_count: u64,
    pub realloc_count: u64,
    pub dealloc_count: u64,
    pub total_allocated_bytes: u64,
    pub live_bytes: u64,
    pub peak_live_bytes: u64,
}

#[cfg(feature = "alloc-stats")]
mod inner {
    #![allow(unsafe_code)]

    use super::AllocSnapshot;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct CountingAllocator;

    static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
    static REALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
    static DEALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
    static TOTAL_ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);
    static LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
    static PEAK_LIVE_BYTES: AtomicU64 = AtomicU64::new(0);

    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;

    fn record_increase(bytes: u64) {
        if bytes == 0 {
            return;
        }
        TOTAL_ALLOCATED_BYTES.fetch_add(bytes, Ordering::Relaxed);
        let live = LIVE_BYTES
            .fetch_add(bytes, Ordering::AcqRel)
            .saturating_add(bytes);
        PEAK_LIVE_BYTES.fetch_max(live, Ordering::AcqRel);
    }

    fn record_decrease(bytes: u64) {
        if bytes == 0 {
            return;
        }
        let _ = LIVE_BYTES.fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            Some(current.saturating_sub(bytes))
        });
    }

    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
                record_increase(layout.size() as u64);
            }
            ptr
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc_zeroed(layout) };
            if !ptr.is_null() {
                ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
                record_increase(layout.size() as u64);
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) };
            DEALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            record_decrease(layout.size() as u64);
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let out = unsafe { System.realloc(ptr, layout, new_size) };
            if !out.is_null() {
                REALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
                let old_bytes = layout.size() as u64;
                let new_bytes = new_size as u64;
                if new_bytes > old_bytes {
                    record_increase(new_bytes - old_bytes);
                } else if old_bytes > new_bytes {
                    record_decrease(old_bytes - new_bytes);
                }
            }
            out
        }
    }

    pub fn is_enabled() -> bool {
        true
    }

    pub fn reset() {
        ALLOC_COUNT.store(0, Ordering::Release);
        REALLOC_COUNT.store(0, Ordering::Release);
        DEALLOC_COUNT.store(0, Ordering::Release);
        TOTAL_ALLOCATED_BYTES.store(0, Ordering::Release);
        LIVE_BYTES.store(0, Ordering::Release);
        PEAK_LIVE_BYTES.store(0, Ordering::Release);
    }

    pub fn snapshot() -> Option<AllocSnapshot> {
        Some(AllocSnapshot {
            alloc_count: ALLOC_COUNT.load(Ordering::Acquire),
            realloc_count: REALLOC_COUNT.load(Ordering::Acquire),
            dealloc_count: DEALLOC_COUNT.load(Ordering::Acquire),
            total_allocated_bytes: TOTAL_ALLOCATED_BYTES.load(Ordering::Acquire),
            live_bytes: LIVE_BYTES.load(Ordering::Acquire),
            peak_live_bytes: PEAK_LIVE_BYTES.load(Ordering::Acquire),
        })
    }
}

#[cfg(not(feature = "alloc-stats"))]
mod inner {
    use super::AllocSnapshot;

    pub fn is_enabled() -> bool {
        false
    }

    pub fn reset() {}

    pub fn snapshot() -> Option<AllocSnapshot> {
        None
    }
}

pub fn is_enabled() -> bool {
    inner::is_enabled()
}

pub fn reset() {
    inner::reset();
}

pub fn snapshot() -> Option<AllocSnapshot> {
    inner::snapshot()
}

#[cfg(all(test, feature = "alloc-stats"))]
mod tests {
    use super::{is_enabled, reset, snapshot};
    use std::hint::black_box;

    #[test]
    fn counting_allocator_tracks_allocs_reallocs_deallocs_and_peak() {
        assert!(is_enabled());
        reset();
        let before = snapshot().unwrap_or_default();
        let mut buffer: Vec<u8> = Vec::with_capacity(4_096);
        buffer.resize(4_096, 1);
        black_box(&buffer);
        buffer.reserve(16_384);
        buffer.resize(16_384, 2);
        black_box(&buffer);
        let peak_during = snapshot().unwrap_or_default();
        drop(buffer);
        let after = snapshot().unwrap_or_default();

        assert!(peak_during.alloc_count > before.alloc_count);
        assert!(peak_during.total_allocated_bytes >= 16_384);
        assert!(peak_during.peak_live_bytes >= 16_384);
        assert!(after.realloc_count > before.realloc_count || after.alloc_count >= 2);
        assert!(after.dealloc_count > before.dealloc_count);
        assert!(after.peak_live_bytes >= peak_during.peak_live_bytes);
    }
}

#[cfg(all(test, not(feature = "alloc-stats")))]
mod tests {
    use super::{is_enabled, reset, snapshot};

    #[test]
    fn disabled_allocator_reports_none() {
        assert!(!is_enabled());
        reset();
        assert_eq!(snapshot(), None);
    }
}
