use docsight_core::{EvictionParticipant, MemoryCoordinator, PressureProbe};
use docsight_worker::OsPressureProbe;
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct HeapBufferParticipant {
    chunk_bytes: usize,
    state: Mutex<HeapBufferState>,
}

struct HeapBufferState {
    chunks: Vec<Vec<u8>>,
    freed_bytes: usize,
}

impl HeapBufferParticipant {
    fn new(chunk_bytes: usize) -> Self {
        Self {
            chunk_bytes,
            state: Mutex::new(HeapBufferState {
                chunks: Vec::new(),
                freed_bytes: 0,
            }),
        }
    }

    fn allocate_chunk(&self) -> Result<usize, Box<dyn std::error::Error>> {
        let mut chunk = vec![0xA5_u8; self.chunk_bytes];
        if let Some(first) = chunk.first_mut() {
            *first = 0x5A;
        }
        if let Some(last) = chunk.last_mut() {
            *last = 0xC3;
        }
        std::hint::black_box(&chunk);
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "buffer state lock poisoned")?;
        guard.chunks.push(chunk);
        Ok(guard.chunks.len().saturating_mul(self.chunk_bytes))
    }

    fn freed_bytes(&self) -> usize {
        self.state
            .lock()
            .map(|guard| guard.freed_bytes)
            .unwrap_or(0)
    }
}

impl EvictionParticipant for HeapBufferParticipant {
    fn resident_bytes(&self) -> usize {
        self.state
            .lock()
            .map(|guard| guard.chunks.len().saturating_mul(self.chunk_bytes))
            .unwrap_or(0)
    }

    fn trim_to_fraction(&self, retain_fraction: f64) -> usize {
        let Ok(mut guard) = self.state.lock() else {
            return 0;
        };
        if self.chunk_bytes == 0 {
            return 0;
        }
        let current = guard.chunks.len().saturating_mul(self.chunk_bytes);
        let target_bytes = ((current as f64) * retain_fraction.clamp(0.0, 1.0)).floor() as usize;
        let target_chunks = target_bytes / self.chunk_bytes;
        if target_chunks < guard.chunks.len() {
            guard.chunks.truncate(target_chunks);
        }
        let remaining = guard.chunks.len().saturating_mul(self.chunk_bytes);
        let freed = current.saturating_sub(remaining);
        guard.freed_bytes = guard.freed_bytes.saturating_add(freed);
        freed
    }
}

#[test]
fn os_pressure_probe_and_coordinator_trim_real_heap_buffers()
-> Result<(), Box<dyn std::error::Error>> {
    const CHUNK_BYTES: usize = 256 * 1024;
    const CHUNK_COUNT: usize = 8;

    let probe = Arc::new(OsPressureProbe::new());
    let coordinator = MemoryCoordinator::with_refresh_interval(
        Arc::clone(&probe) as Arc<dyn PressureProbe>,
        Duration::ZERO,
    );
    let mem = coordinator
        .memory_snapshot()
        .ok_or("OsPressureProbe returned no memory snapshot")?;
    assert!(mem.total_bytes > 0);
    assert!(mem.available_bytes > 0);
    assert!(mem.process_rss_bytes.is_some_and(|rss| rss > 0));

    let disk = coordinator
        .disk_snapshot(&std::env::temp_dir())
        .ok_or("OsPressureProbe returned no disk snapshot")?;
    assert!(disk.total_bytes > 0);
    assert!(disk.available_bytes <= disk.total_bytes);

    let participant = Arc::new(HeapBufferParticipant::new(CHUNK_BYTES));
    coordinator.register(Arc::downgrade(&participant) as _);
    for _ in 0..CHUNK_COUNT {
        let _ = participant.allocate_chunk()?;
    }
    let initial_bytes = CHUNK_COUNT * CHUNK_BYTES;
    assert_eq!(coordinator.total_participant_bytes(), initial_bytes);

    let half_freed = coordinator.trim_all(0.5);
    assert_eq!(half_freed, initial_bytes / 2);
    assert_eq!(participant.resident_bytes(), initial_bytes / 2);
    assert_eq!(participant.freed_bytes(), initial_bytes / 2);
    assert_eq!(coordinator.total_participant_bytes(), initial_bytes / 2);

    let level = coordinator.refresh_and_enforce();
    assert_eq!(level, coordinator.current_level());

    let _ = coordinator.trim_all(0.0);
    assert_eq!(participant.resident_bytes(), 0);
    assert_eq!(participant.freed_bytes(), initial_bytes);
    assert_eq!(coordinator.total_participant_bytes(), 0);
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux_live {
    use super::HeapBufferParticipant;
    use docsight_core::{EvictionParticipant, MemoryCoordinator, PressureLevel, PressureProbe};
    use docsight_worker::OsPressureProbe;
    use serde_json::Value;
    use std::path::{Component, Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::time::Duration;

    fn env_flag_enabled(name: &str) -> bool {
        std::env::var(name).ok().as_deref() == Some("1")
    }

    fn parse_cgroup_limit_file(path: &Path) -> Option<u64> {
        let text = std::fs::read_to_string(path).ok()?;
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed == "max" {
            return None;
        }
        trimmed.parse::<u64>().ok()
    }

    fn read_live_cgroup_v2_memory_expected() -> (Option<u64>, Option<u64>) {
        let Ok(proc_cgroup) = std::fs::read_to_string("/proc/self/cgroup") else {
            return (None, None);
        };
        let Some(relative) = proc_cgroup.lines().find_map(|line| {
            let rel = line.strip_prefix("0::")?.trim_start_matches('/');
            if Path::new(rel)
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            {
                return None;
            }
            Some(rel)
        }) else {
            return (None, None);
        };
        let root = Path::new("/sys/fs/cgroup");
        let start = if relative.is_empty() {
            root.to_path_buf()
        } else {
            root.join(relative)
        };
        let mut base_current = None;
        let mut tightest: Option<(u64, Option<u64>)> = None;
        let mut cursor = start.as_path();
        loop {
            let current = parse_cgroup_limit_file(&cursor.join("memory.current"));
            if cursor == start.as_path() {
                base_current = current;
            }
            let max_limit = parse_cgroup_limit_file(&cursor.join("memory.max"));
            let high_limit = parse_cgroup_limit_file(&cursor.join("memory.high"));
            let level_limit = match (max_limit, high_limit) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            if let Some(limit) = level_limit {
                let replace = match tightest {
                    None => true,
                    Some((best_limit, best_current)) => {
                        let candidate_headroom = current
                            .map(|cur| limit.saturating_sub(cur))
                            .unwrap_or(limit);
                        let best_headroom = best_current
                            .map(|cur| best_limit.saturating_sub(cur))
                            .unwrap_or(best_limit);
                        candidate_headroom < best_headroom
                            || (candidate_headroom == best_headroom && limit < best_limit)
                    }
                };
                if replace {
                    tightest = Some((limit, current));
                }
            }
            if cursor == root {
                break;
            }
            let Some(parent) = cursor.parent() else {
                break;
            };
            if !parent.starts_with(root) {
                break;
            }
            cursor = parent;
        }
        match tightest {
            Some((limit, current)) => (Some(limit), current.or(base_current)),
            None => (None, base_current),
        }
    }

    fn verify_agent_envelope(stdout: &[u8]) -> Result<Value, Box<dyn std::error::Error>> {
        let value: Value = serde_json::from_slice(stdout)?;
        assert_eq!(
            value.get("schema").and_then(Value::as_str),
            Some("docsight.agent/v2")
        );
        assert!(
            value
                .get("engine")
                .and_then(Value::as_str)
                .is_some_and(|engine| !engine.is_empty())
        );
        let document = value
            .get("document")
            .and_then(Value::as_object)
            .ok_or("missing document object in agent envelope")?;
        let doc_id = document
            .get("id")
            .and_then(Value::as_str)
            .ok_or("missing document.id")?;
        assert!(
            doc_id.starts_with("doc_")
                && doc_id.len() == 36
                && doc_id[4..]
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        let sha256 = document
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or("missing document.sha256")?;
        assert!(
            sha256.len() == 64
                && sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        assert!(value.get("result").is_some_and(Value::is_object));
        assert!(value.get("warnings").is_some_and(Value::is_array));
        assert!(value.get("limits").is_some_and(Value::is_object));
        Ok(value)
    }

    #[test]
    fn linux_live_probe_reports_system_cgroup_v2_and_psi() -> Result<(), Box<dyn std::error::Error>>
    {
        let probe = OsPressureProbe::new();
        let snapshot = probe
            .memory_snapshot()
            .ok_or("OsPressureProbe returned no Linux memory snapshot")?;
        assert!(snapshot.total_bytes > 0);
        assert!(snapshot.available_bytes > 0);
        assert!(snapshot.process_rss_bytes.is_some_and(|rss| rss > 0));

        let expect_cgroup = env_flag_enabled("DOCSIGHT_EXPECT_CGROUP_V2_LIMIT");
        let (expected_limit, expected_current) = read_live_cgroup_v2_memory_expected();
        if expect_cgroup {
            assert!(
                expected_limit.is_some(),
                "DOCSIGHT_EXPECT_CGROUP_V2_LIMIT=1 but no live cgroup v2 limit was found"
            );
            assert!(
                snapshot.cgroup_limit_bytes.is_some(),
                "DOCSIGHT_EXPECT_CGROUP_V2_LIMIT=1 but OsPressureProbe reported cgroup_limit_bytes=None"
            );
        }
        if let Some(limit) = expected_limit {
            assert_eq!(snapshot.cgroup_limit_bytes, Some(limit));
            let current = snapshot
                .cgroup_current_bytes
                .ok_or("bounded cgroup v2 reported cgroup_current_bytes=None")?;
            assert!(
                current > 0 && current < limit,
                "current={current} limit={limit}"
            );
            assert!(expected_current.is_some_and(|val| val > 0));
        }

        let expect_psi = env_flag_enabled("DOCSIGHT_EXPECT_PSI");
        let psi_readable = std::fs::read_to_string("/proc/pressure/memory").is_ok();
        if expect_psi {
            assert!(
                psi_readable,
                "DOCSIGHT_EXPECT_PSI=1 but /proc/pressure/memory is not readable"
            );
            assert!(
                snapshot.psi_some_avg10_millipct.is_some(),
                "DOCSIGHT_EXPECT_PSI=1 but OsPressureProbe reported psi_some_avg10_millipct=None"
            );
        }
        if psi_readable {
            assert!(snapshot.psi_some_avg10_millipct.is_some());
        }

        eprintln!(
            "live_telemetry total={} available={} rss={:?} cgroup_limit={:?} cgroup_current={:?} psi_some_avg10_millipct={:?} ratio={:.4}",
            snapshot.total_bytes,
            snapshot.available_bytes,
            snapshot.process_rss_bytes,
            snapshot.cgroup_limit_bytes,
            snapshot.cgroup_current_bytes,
            snapshot.psi_some_avg10_millipct,
            snapshot.available_ratio()
        );
        Ok(())
    }

    #[test]
    fn linux_cgroup_v2_pressure_triggers_coordinator_eviction()
    -> Result<(), Box<dyn std::error::Error>> {
        const CHUNK_BYTES: usize = 4 * 1024 * 1024;

        let probe = Arc::new(OsPressureProbe::new());
        let coordinator = MemoryCoordinator::with_refresh_interval(
            Arc::clone(&probe) as Arc<dyn PressureProbe>,
            Duration::from_millis(10),
        );
        let initial = probe
            .memory_snapshot()
            .ok_or("OsPressureProbe returned no Linux memory snapshot")?;
        let expect_cgroup = env_flag_enabled("DOCSIGHT_EXPECT_CGROUP_V2_LIMIT");
        let Some(limit) = initial.cgroup_limit_bytes else {
            if expect_cgroup {
                return Err(
                    "DOCSIGHT_EXPECT_CGROUP_V2_LIMIT=1 but cgroup_limit_bytes is None".into(),
                );
            }
            let participant = Arc::new(HeapBufferParticipant::new(CHUNK_BYTES));
            coordinator.register(Arc::downgrade(&participant) as _);
            for _ in 0..4 {
                let _ = participant.allocate_chunk()?;
            }
            let _ = coordinator.refresh_and_enforce();
            let freed = coordinator.trim_all(0.0);
            assert_eq!(freed, 4 * CHUNK_BYTES);
            assert_eq!(participant.resident_bytes(), 0);
            eprintln!("unbounded_linux_host_check freed={freed}");
            return Ok(());
        };

        let baseline_current = initial
            .cgroup_current_bytes
            .ok_or("bounded cgroup v2 reported cgroup_current_bytes=None")?;
        let safe_ceiling = limit.saturating_mul(88) / 100;
        let participant = Arc::new(HeapBufferParticipant::new(CHUNK_BYTES));
        coordinator.register(Arc::downgrade(&participant) as _);

        let mut peak_current = baseline_current;
        loop {
            let snap = probe
                .memory_snapshot()
                .ok_or("OsPressureProbe returned no Linux memory snapshot during load")?;
            let cur = snap
                .cgroup_current_bytes
                .ok_or("bounded cgroup v2 lost cgroup_current_bytes during load")?;
            if cur > peak_current {
                peak_current = cur;
            }
            if snap.available_ratio() <= 0.25 || snap.pressure_level() > PressureLevel::Normal {
                break;
            }
            if cur.saturating_add(CHUNK_BYTES as u64) > safe_ceiling {
                break;
            }
            let _ = participant.allocate_chunk()?;
        }

        let pre_evict = probe
            .memory_snapshot()
            .ok_or("OsPressureProbe returned no Linux memory snapshot before eviction")?;
        let pre_evict_current = pre_evict
            .cgroup_current_bytes
            .ok_or("bounded cgroup v2 lost cgroup_current_bytes before eviction")?;
        if pre_evict_current > peak_current {
            peak_current = pre_evict_current;
        }
        assert!(
            pre_evict.available_ratio() <= 0.25
                && pre_evict.pressure_level() > PressureLevel::Normal,
            "failed to enter cgroup v2 pressure below safe ceiling: limit={limit} baseline={baseline_current} peak={peak_current} safe_ceiling={safe_ceiling} ratio={:.4} level={:?}",
            pre_evict.available_ratio(),
            pre_evict.pressure_level()
        );

        let resident_before = participant.resident_bytes();
        assert!(resident_before > 0);
        std::thread::sleep(Duration::from_millis(15));
        let enforced_level = coordinator.refresh_and_enforce();
        assert!(enforced_level > PressureLevel::Normal);

        let evicted_bytes = participant.freed_bytes();
        let resident_after = participant.resident_bytes();
        assert!(
            evicted_bytes > 0,
            "expected coordinator eviction to free heap buffers"
        );
        assert!(
            resident_after < resident_before,
            "resident_after={resident_after} resident_before={resident_before}"
        );

        let post_evict = probe
            .memory_snapshot()
            .ok_or("OsPressureProbe returned no Linux memory snapshot after eviction")?;
        let post_evict_current = post_evict
            .cgroup_current_bytes
            .ok_or("bounded cgroup v2 lost cgroup_current_bytes after eviction")?;
        assert!(
            post_evict_current < peak_current,
            "expected cgroup_current_bytes to drop after eviction: post_evict={post_evict_current} peak={peak_current}"
        );

        let final_freed = coordinator.trim_all(0.0);
        assert_eq!(participant.resident_bytes(), 0);
        let post_full_trim = probe
            .memory_snapshot()
            .ok_or("OsPressureProbe returned no Linux memory snapshot after full trim")?;
        let post_full_trim_current = post_full_trim
            .cgroup_current_bytes
            .ok_or("bounded cgroup v2 lost cgroup_current_bytes after full trim")?;
        assert!(post_full_trim_current < peak_current);
        if final_freed > 0 {
            assert!(
                post_full_trim_current < post_evict_current,
                "expected full trim to reduce cgroup_current_bytes further: post_full_trim={post_full_trim_current} post_evict={post_evict_current}"
            );
        }

        eprintln!(
            "cgroup_eviction limit={limit} baseline={baseline_current} peak={peak_current} level={enforced_level:?} pre_ratio={:.4} resident_before={resident_before} resident_after={resident_after} evicted={evicted_bytes} post_evict={post_evict_current} post_full_trim={post_full_trim_current} psi={:?}",
            pre_evict.available_ratio(),
            post_evict.psi_some_avg10_millipct
        );
        Ok(())
    }

    #[test]
    fn linux_container_cli_runs_offline_under_cgroup_limit()
    -> Result<(), Box<dyn std::error::Error>> {
        let Some(bin_os) = std::env::var_os("DOCSIGHT_CONTAINER_BIN") else {
            eprintln!("DOCSIGHT_CONTAINER_BIN unset; container CLI check not requested");
            return Ok(());
        };
        let bin_path = PathBuf::from(bin_os);
        assert!(
            bin_path.is_file(),
            "missing DOCSIGHT_CONTAINER_BIN at {}",
            bin_path.display()
        );

        let fixtures_dir = PathBuf::from(
            std::env::var_os("DOCSIGHT_FIXTURES_DIR")
                .ok_or("DOCSIGHT_FIXTURES_DIR must be set when DOCSIGHT_CONTAINER_BIN is set")?,
        );
        let docx_path = fixtures_dir.join("sample_headings.docx");
        let pdf_path = fixtures_dir.join("sample_render.pdf");
        assert!(
            docx_path.is_file(),
            "missing fixture {}",
            docx_path.display()
        );
        assert!(pdf_path.is_file(), "missing fixture {}", pdf_path.display());

        if env_flag_enabled("DOCSIGHT_EXPECT_CGROUP_V2_LIMIT") {
            let snap = OsPressureProbe::new()
                .memory_snapshot()
                .ok_or("OsPressureProbe returned no snapshot before CLI run")?;
            assert!(snap.cgroup_limit_bytes.is_some());
        }

        let inspect_output = Command::new(&bin_path)
            .args(["--agent", "inspect"])
            .arg(&docx_path)
            .output()?;
        assert!(
            inspect_output.status.success(),
            "inspect failed ({:?}): stderr={}",
            inspect_output.status.code(),
            String::from_utf8_lossy(&inspect_output.stderr)
        );
        let _ = verify_agent_envelope(&inspect_output.stdout)?;

        let temp_dir = tempfile::tempdir()?;
        let out_png = temp_dir.path().join("page1.png");
        let render_output = Command::new(&bin_path)
            .args(["--agent", "render"])
            .arg(&pdf_path)
            .args(["--page", "1", "--dpi", "72", "--out"])
            .arg(&out_png)
            .output()?;
        assert!(
            render_output.status.success(),
            "render failed ({:?}): stderr={}",
            render_output.status.code(),
            String::from_utf8_lossy(&render_output.stderr)
        );
        let _ = verify_agent_envelope(&render_output.stdout)?;
        let png_bytes = std::fs::read(&out_png)?;
        assert!(
            png_bytes.len() > 8 && &png_bytes[..8] == b"\x89PNG\r\n\x1a\n",
            "rendered output is not a valid PNG ({} bytes)",
            png_bytes.len()
        );

        eprintln!(
            "container_cli_ok inspect_stdout_bytes={} render_stdout_bytes={} png_bytes={}",
            inspect_output.stdout.len(),
            render_output.stdout.len(),
            png_bytes.len()
        );
        Ok(())
    }
}
