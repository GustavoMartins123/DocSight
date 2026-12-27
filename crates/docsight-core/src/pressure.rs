use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

pub const DEFAULT_REFRESH_INTERVAL: Duration = Duration::from_millis(250);

const MODERATE_ENTER_AVAIL_RATIO: f64 = 0.25;
const MODERATE_EXIT_AVAIL_RATIO: f64 = 0.30;
const ELEVATED_ENTER_AVAIL_RATIO: f64 = 0.12;
const ELEVATED_EXIT_AVAIL_RATIO: f64 = 0.18;
const CRITICAL_ENTER_AVAIL_RATIO: f64 = 0.05;
const CRITICAL_EXIT_AVAIL_RATIO: f64 = 0.10;

const MODERATE_ENTER_PSI_MILLIPCT: u32 = 2_500;
const MODERATE_EXIT_PSI_MILLIPCT: u32 = 1_000;
const ELEVATED_ENTER_PSI_MILLIPCT: u32 = 10_000;
const ELEVATED_EXIT_PSI_MILLIPCT: u32 = 6_000;
const CRITICAL_ENTER_PSI_MILLIPCT: u32 = 30_000;
const CRITICAL_EXIT_PSI_MILLIPCT: u32 = 20_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PressureLevel {
    Normal,
    Moderate,
    Elevated,
    Critical,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SystemMemorySnapshot {
    pub total_bytes: u64,
    pub available_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_rss_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_limit_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_current_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psi_some_avg10_millipct: Option<u32>,
}

impl SystemMemorySnapshot {
    pub fn effective_total_bytes(&self) -> u64 {
        match self.cgroup_limit_bytes {
            Some(limit) if limit > 0 && self.total_bytes > 0 => self.total_bytes.min(limit),
            Some(limit) if limit > 0 => limit,
            _ => self.total_bytes,
        }
    }

    pub fn effective_available_bytes(&self) -> u64 {
        let mut available = self.available_bytes;
        if let (Some(limit), Some(current)) = (self.cgroup_limit_bytes, self.cgroup_current_bytes)
            && limit > 0
        {
            available = available.min(limit.saturating_sub(current));
        }
        available
    }

    pub fn available_ratio(&self) -> f64 {
        let total = self.effective_total_bytes();
        if total == 0 {
            return 1.0;
        }
        let available = self.effective_available_bytes().min(total);
        available as f64 / total as f64
    }

    pub fn pressure_level(&self) -> PressureLevel {
        let ratio = self.available_ratio();
        let psi = self.psi_some_avg10_millipct.unwrap_or(0);
        if ratio <= CRITICAL_ENTER_AVAIL_RATIO || psi >= CRITICAL_ENTER_PSI_MILLIPCT {
            PressureLevel::Critical
        } else if ratio <= ELEVATED_ENTER_AVAIL_RATIO || psi >= ELEVATED_ENTER_PSI_MILLIPCT {
            PressureLevel::Elevated
        } else if ratio <= MODERATE_ENTER_AVAIL_RATIO || psi >= MODERATE_ENTER_PSI_MILLIPCT {
            PressureLevel::Moderate
        } else {
            PressureLevel::Normal
        }
    }
}

pub fn next_pressure_level(
    current: PressureLevel,
    snapshot: &SystemMemorySnapshot,
) -> PressureLevel {
    let raw = snapshot.pressure_level();
    if raw >= current {
        return raw;
    }
    let ratio = snapshot.available_ratio();
    let psi = snapshot.psi_some_avg10_millipct.unwrap_or(0);
    let mut level = current;
    if level == PressureLevel::Critical
        && ratio >= CRITICAL_EXIT_AVAIL_RATIO
        && psi < CRITICAL_EXIT_PSI_MILLIPCT
    {
        level = PressureLevel::Elevated;
    }
    if level == PressureLevel::Elevated
        && ratio >= ELEVATED_EXIT_AVAIL_RATIO
        && psi < ELEVATED_EXIT_PSI_MILLIPCT
    {
        level = PressureLevel::Moderate;
    }
    if level == PressureLevel::Moderate
        && ratio >= MODERATE_EXIT_AVAIL_RATIO
        && psi < MODERATE_EXIT_PSI_MILLIPCT
    {
        level = PressureLevel::Normal;
    }
    level
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiskSpaceSnapshot {
    pub available_bytes: u64,
    pub total_bytes: u64,
}

pub trait PressureProbe: Send + Sync {
    fn memory_snapshot(&self) -> Option<SystemMemorySnapshot>;
    fn disk_snapshot(&self, path: &Path) -> Option<DiskSpaceSnapshot>;
}

pub struct NullPressureProbe;

impl PressureProbe for NullPressureProbe {
    fn memory_snapshot(&self) -> Option<SystemMemorySnapshot> {
        None
    }

    fn disk_snapshot(&self, _path: &Path) -> Option<DiskSpaceSnapshot> {
        None
    }
}

pub trait EvictionParticipant: Send + Sync {
    fn resident_bytes(&self) -> usize;
    fn trim_to_fraction(&self, retain_fraction: f64) -> usize;
}

struct MemoryLedgerInner {
    resident_bytes: AtomicUsize,
    pinned_bytes: AtomicUsize,
}

#[derive(Clone)]
pub struct MemoryLedger {
    inner: Arc<MemoryLedgerInner>,
}

impl Default for MemoryLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryLedger {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(MemoryLedgerInner {
                resident_bytes: AtomicUsize::new(0),
                pinned_bytes: AtomicUsize::new(0),
            }),
        }
    }

    pub fn record_resident_add(&self, bytes: usize) {
        saturating_fetch_add(&self.inner.resident_bytes, bytes);
    }

    pub fn record_resident_sub(&self, bytes: usize) {
        saturating_fetch_sub(&self.inner.resident_bytes, bytes);
    }

    pub fn pin_resident(&self, bytes: usize) -> PinGuard {
        saturating_fetch_add(&self.inner.pinned_bytes, bytes);
        PinGuard {
            inner: Arc::clone(&self.inner),
            bytes,
            includes_resident: false,
        }
    }

    pub fn pin_transient(&self, bytes: usize) -> PinGuard {
        saturating_fetch_add(&self.inner.resident_bytes, bytes);
        saturating_fetch_add(&self.inner.pinned_bytes, bytes);
        PinGuard {
            inner: Arc::clone(&self.inner),
            bytes,
            includes_resident: true,
        }
    }

    pub fn resident_bytes(&self) -> usize {
        self.inner.resident_bytes.load(Ordering::Acquire)
    }

    pub fn pinned_bytes(&self) -> usize {
        self.inner.pinned_bytes.load(Ordering::Acquire)
    }
}

pub struct PinGuard {
    inner: Arc<MemoryLedgerInner>,
    bytes: usize,
    includes_resident: bool,
}

impl PinGuard {
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        saturating_fetch_sub(&self.inner.pinned_bytes, self.bytes);
        if self.includes_resident {
            saturating_fetch_sub(&self.inner.resident_bytes, self.bytes);
        }
    }
}

fn saturating_fetch_add(target: &AtomicUsize, delta: usize) {
    let _ = target.fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
        Some(current.saturating_add(delta))
    });
}

fn saturating_fetch_sub(target: &AtomicUsize, delta: usize) {
    let _ = target.fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
        Some(current.saturating_sub(delta))
    });
}

struct CoordinatorState {
    last_sample: Option<(Instant, Option<SystemMemorySnapshot>)>,
    level: PressureLevel,
    disk_samples: BTreeMap<PathBuf, (Instant, Option<DiskSpaceSnapshot>)>,
    participants: Vec<Weak<dyn EvictionParticipant>>,
}

pub struct MemoryCoordinator {
    probe: Arc<dyn PressureProbe>,
    ledger: MemoryLedger,
    refresh_interval: Duration,
    state: Mutex<CoordinatorState>,
}

impl MemoryCoordinator {
    pub fn new(probe: Arc<dyn PressureProbe>) -> Self {
        Self::with_refresh_interval(probe, DEFAULT_REFRESH_INTERVAL)
    }

    pub fn with_refresh_interval(
        probe: Arc<dyn PressureProbe>,
        refresh_interval: Duration,
    ) -> Self {
        Self {
            probe,
            ledger: MemoryLedger::new(),
            refresh_interval,
            state: Mutex::new(CoordinatorState {
                last_sample: None,
                level: PressureLevel::Normal,
                disk_samples: BTreeMap::new(),
                participants: Vec::new(),
            }),
        }
    }

    pub fn ledger(&self) -> &MemoryLedger {
        &self.ledger
    }

    pub fn probe(&self) -> &Arc<dyn PressureProbe> {
        &self.probe
    }

    pub fn current_level(&self) -> PressureLevel {
        self.state
            .lock()
            .map(|state| state.level)
            .unwrap_or(PressureLevel::Normal)
    }

    pub fn register(&self, participant: Weak<dyn EvictionParticipant>) {
        if let Ok(mut state) = self.state.lock() {
            state.participants.retain(|entry| entry.strong_count() > 0);
            state.participants.push(participant);
        }
    }

    pub fn memory_snapshot(&self) -> Option<SystemMemorySnapshot> {
        let now = Instant::now();
        {
            let state = self.state.lock().ok()?;
            if let Some((sampled_at, snapshot)) = state.last_sample
                && now.duration_since(sampled_at) < self.refresh_interval
            {
                return snapshot;
            }
        }
        let snapshot = self.probe.memory_snapshot();
        if let Ok(mut state) = self.state.lock() {
            state.last_sample = Some((now, snapshot));
            state.level = match snapshot {
                Some(sample) => next_pressure_level(state.level, &sample),
                None => PressureLevel::Normal,
            };
        }
        snapshot
    }

    pub fn disk_snapshot(&self, path: &Path) -> Option<DiskSpaceSnapshot> {
        let now = Instant::now();
        {
            let state = self.state.lock().ok()?;
            if let Some((sampled_at, snapshot)) = state.disk_samples.get(path)
                && now.duration_since(*sampled_at) < self.refresh_interval
            {
                return *snapshot;
            }
        }
        let snapshot = self.probe.disk_snapshot(path);
        if let Ok(mut state) = self.state.lock() {
            state
                .disk_samples
                .insert(path.to_path_buf(), (now, snapshot));
        }
        snapshot
    }

    pub fn refresh_and_enforce(&self) -> PressureLevel {
        let now = Instant::now();
        let needs_refresh = self
            .state
            .lock()
            .ok()
            .is_some_and(|state| match state.last_sample {
                Some((sampled_at, _)) => now.duration_since(sampled_at) >= self.refresh_interval,
                None => true,
            });
        let fresh = if needs_refresh {
            Some(self.probe.memory_snapshot())
        } else {
            None
        };
        let level = {
            let Ok(mut state) = self.state.lock() else {
                return PressureLevel::Normal;
            };
            if let Some(snapshot) = fresh {
                state.last_sample = Some((now, snapshot));
                state.level = match snapshot {
                    Some(sample) => next_pressure_level(state.level, &sample),
                    None => PressureLevel::Normal,
                };
            }
            state.level
        };
        match level {
            PressureLevel::Normal => {}
            PressureLevel::Moderate => {
                let _ = self.trim_all(0.75);
            }
            PressureLevel::Elevated => {
                let _ = self.trim_all(0.40);
            }
            PressureLevel::Critical => {
                let _ = self.trim_all(0.0);
            }
        }
        level
    }

    pub fn should_spill(&self) -> bool {
        let level = self.refresh_and_enforce();
        matches!(level, PressureLevel::Elevated | PressureLevel::Critical)
    }

    pub fn trim_all(&self, retain_fraction: f64) -> usize {
        let fraction = retain_fraction.clamp(0.0, 1.0);
        let participants = {
            let Ok(mut state) = self.state.lock() else {
                return 0;
            };
            let mut active = Vec::new();
            state.participants.retain(|entry| match entry.upgrade() {
                Some(participant) => {
                    active.push(participant);
                    true
                }
                None => false,
            });
            active
        };
        let mut freed = 0_usize;
        for participant in participants {
            freed = freed.saturating_add(participant.trim_to_fraction(fraction));
        }
        freed
    }

    pub fn total_participant_bytes(&self) -> usize {
        let participants = {
            let Ok(mut state) = self.state.lock() else {
                return 0;
            };
            let mut active = Vec::new();
            state.participants.retain(|entry| match entry.upgrade() {
                Some(participant) => {
                    active.push(participant);
                    true
                }
                None => false,
            });
            active
        };
        participants.into_iter().fold(0_usize, |acc, item| {
            acc.saturating_add(item.resident_bytes())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DiskSpaceSnapshot, EvictionParticipant, MemoryCoordinator, MemoryLedger, PressureLevel,
        PressureProbe, SystemMemorySnapshot,
    };
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct ScriptedProbe {
        snapshot: Mutex<Option<SystemMemorySnapshot>>,
        calls: AtomicUsize,
    }

    impl PressureProbe for ScriptedProbe {
        fn memory_snapshot(&self) -> Option<SystemMemorySnapshot> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            self.snapshot.lock().ok().and_then(|guard| *guard)
        }

        fn disk_snapshot(&self, _path: &Path) -> Option<DiskSpaceSnapshot> {
            Some(DiskSpaceSnapshot {
                available_bytes: 1_000_000,
                total_bytes: 2_000_000,
            })
        }
    }

    struct FakeParticipant {
        bytes: AtomicUsize,
    }

    impl EvictionParticipant for FakeParticipant {
        fn resident_bytes(&self) -> usize {
            self.bytes.load(Ordering::Acquire)
        }

        fn trim_to_fraction(&self, retain_fraction: f64) -> usize {
            let current = self.bytes.load(Ordering::Acquire);
            let target = ((current as f64) * retain_fraction.clamp(0.0, 1.0)).floor() as usize;
            let freed = current.saturating_sub(target);
            self.bytes.store(target, Ordering::Release);
            freed
        }
    }

    fn snapshot(total: u64, available: u64) -> SystemMemorySnapshot {
        SystemMemorySnapshot {
            total_bytes: total,
            available_bytes: available,
            process_rss_bytes: Some(10),
            cgroup_limit_bytes: None,
            cgroup_current_bytes: None,
            psi_some_avg10_millipct: None,
        }
    }

    #[test]
    fn ledger_accounts_resident_and_pinned_without_double_counting() {
        let ledger = MemoryLedger::new();
        ledger.record_resident_add(100);
        let resident_pin = ledger.pin_resident(40);
        assert_eq!(ledger.resident_bytes(), 100);
        assert_eq!(ledger.pinned_bytes(), 40);

        let transient_pin = ledger.pin_transient(50);
        assert_eq!(ledger.resident_bytes(), 150);
        assert_eq!(ledger.pinned_bytes(), 90);
        assert_eq!(transient_pin.bytes(), 50);

        drop(transient_pin);
        assert_eq!(ledger.resident_bytes(), 100);
        assert_eq!(ledger.pinned_bytes(), 40);

        drop(resident_pin);
        assert_eq!(ledger.resident_bytes(), 100);
        assert_eq!(ledger.pinned_bytes(), 0);

        ledger.record_resident_sub(100);
        assert_eq!(ledger.resident_bytes(), 0);
    }

    #[test]
    fn coordinator_applies_hysteresis_ttl_and_eviction() -> Result<(), Box<dyn std::error::Error>> {
        let probe = Arc::new(ScriptedProbe {
            snapshot: Mutex::new(Some(snapshot(1000, 800))),
            calls: AtomicUsize::new(0),
        });
        let coordinator = MemoryCoordinator::with_refresh_interval(
            Arc::clone(&probe) as Arc<dyn PressureProbe>,
            Duration::ZERO,
        );
        let participant = Arc::new(FakeParticipant {
            bytes: AtomicUsize::new(1_000),
        });
        coordinator.register(Arc::downgrade(&participant) as _);

        assert_eq!(coordinator.refresh_and_enforce(), PressureLevel::Normal);
        assert_eq!(participant.resident_bytes(), 1_000);

        *probe.snapshot.lock().map_err(|_| "lock poisoned")? = Some(snapshot(1000, 240));
        assert_eq!(coordinator.refresh_and_enforce(), PressureLevel::Moderate);
        assert_eq!(participant.resident_bytes(), 750);

        *probe.snapshot.lock().map_err(|_| "lock poisoned")? = Some(snapshot(1000, 270));
        assert_eq!(coordinator.refresh_and_enforce(), PressureLevel::Moderate);

        *probe.snapshot.lock().map_err(|_| "lock poisoned")? = Some(snapshot(1000, 310));
        assert_eq!(coordinator.refresh_and_enforce(), PressureLevel::Normal);

        *probe.snapshot.lock().map_err(|_| "lock poisoned")? = Some(snapshot(1000, 40));
        assert!(coordinator.should_spill());
        assert_eq!(coordinator.current_level(), PressureLevel::Critical);
        assert_eq!(participant.resident_bytes(), 0);

        let cached_coordinator = MemoryCoordinator::with_refresh_interval(
            Arc::clone(&probe) as Arc<dyn PressureProbe>,
            Duration::from_secs(60),
        );
        let before = probe.calls.load(Ordering::Acquire);
        let _ = cached_coordinator.memory_snapshot();
        let _ = cached_coordinator.memory_snapshot();
        assert_eq!(probe.calls.load(Ordering::Acquire), before + 1);
        Ok(())
    }

    #[test]
    fn cgroup_limits_bound_effective_memory_and_psi_raises_pressure() {
        let constrained = SystemMemorySnapshot {
            total_bytes: 16_000,
            available_bytes: 12_000,
            process_rss_bytes: Some(500),
            cgroup_limit_bytes: Some(1_000),
            cgroup_current_bytes: Some(960),
            psi_some_avg10_millipct: None,
        };
        assert_eq!(constrained.effective_total_bytes(), 1_000);
        assert_eq!(constrained.effective_available_bytes(), 40);
        assert_eq!(constrained.pressure_level(), PressureLevel::Critical);

        let psi_spike = SystemMemorySnapshot {
            total_bytes: 16_000,
            available_bytes: 12_000,
            process_rss_bytes: Some(500),
            cgroup_limit_bytes: None,
            cgroup_current_bytes: None,
            psi_some_avg10_millipct: Some(12_000),
        };
        assert_eq!(psi_spike.pressure_level(), PressureLevel::Elevated);
    }
}
