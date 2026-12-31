use std::collections::hash_map::DefaultHasher;
use std::fs::{self, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};

use crate::pilot::read_pilot_bench_pid;
use crate::types::{BenchInfo, BenchManager, BenchRunMode, BenchStatus, RunningBenchRecord};

const RUNNING_BENCHES_FILE: &str = "running-benches.json";
const LOCKS_SUBDIR: &str = "locks";
const LOGS_SUBDIR: &str = "logs";

pub fn default_data_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(xdg).join("frappe-studio");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(home).join(".local/share/frappe-studio");
    }
    std::env::temp_dir().join("frappe-studio")
}

pub fn bench_log_path(data_dir: &Path, bench_path: &Path) -> PathBuf {
    let key = stable_path_key(bench_path);
    data_dir.join(LOGS_SUBDIR).join(format!("bench-{key}.log"))
}

fn stable_path_key(path: &Path) -> String {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut hasher = DefaultHasher::new();
    canonical.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(unix)]
pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    let result = unsafe { libc::kill(raw_pid, 0) };
    if result == 0 {
        return true;
    }
    matches!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(code) if code == libc::EPERM
    )
}

#[cfg(not(unix))]
pub fn is_process_alive(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
pub fn stop_process_group(pgid: u32, grace_timeout: Duration) -> Result<()> {
    if pgid == 0 {
        return Ok(());
    }
    let raw_pgid = libc::pid_t::try_from(pgid).context("pgid out of range")?;
    let target_group = -raw_pgid;

    let term_result = unsafe { libc::kill(target_group, libc::SIGTERM) };
    if term_result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(error).with_context(|| format!("sending SIGTERM to process group {pgid}"));
    }

    let deadline = Instant::now() + grace_timeout;
    while Instant::now() < deadline {
        if !is_process_group_alive(raw_pgid) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let kill_result = unsafe { libc::kill(target_group, libc::SIGKILL) };
    if kill_result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).with_context(|| format!("sending SIGKILL to process group {pgid}"));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_process_group_alive(raw_pgid: libc::pid_t) -> bool {
    let result = unsafe { libc::kill(-raw_pgid, 0) };
    if result == 0 {
        return true;
    }
    matches!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(code) if code == libc::EPERM
    )
}

#[cfg(not(unix))]
pub fn stop_process_group(_pgid: u32, _grace_timeout: Duration) -> Result<()> {
    bail!("Stopping POSIX process groups is only supported on Unix hosts.")
}

pub struct BenchLock {
    lock_path: PathBuf,
}

impl BenchLock {
    pub fn acquire(data_dir: &Path, bench_path: &Path) -> Result<Self> {
        let locks_dir = data_dir.join(LOCKS_SUBDIR);
        fs::create_dir_all(&locks_dir)?;
        let lock_path = locks_dir.join(format!("{}.lock", stable_path_key(bench_path)));

        for attempt in 0..2 {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut file) => {
                    writeln!(file, "{}", std::process::id())?;
                    return Ok(Self { lock_path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if attempt == 0 && is_stale_lock(&lock_path) {
                        if let Err(remove_error) = fs::remove_file(&lock_path) {
                            if remove_error.kind() != std::io::ErrorKind::NotFound {
                                return Err(remove_error).with_context(|| {
                                    format!("removing stale lock {}", lock_path.display())
                                });
                            }
                        }
                        continue;
                    }
                    bail!(
                        "Another Frappe Studio operation is already running on {}.",
                        bench_path.display()
                    );
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("acquiring lock {}", lock_path.display()));
                }
            }
        }

        bail!(
            "Failed to acquire bench lock for {}.",
            bench_path.display()
        )
    }
}

impl Drop for BenchLock {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.lock_path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "frappe_studio_core: failed to remove lock {}: {error}",
                    self.lock_path.display()
                );
            }
        }
    }
}

fn is_stale_lock(lock_path: &Path) -> bool {
    let Ok(content) = fs::read_to_string(lock_path) else {
        return false;
    };
    let Ok(pid) = content.trim().parse::<u32>() else {
        return true;
    };
    !is_process_alive(pid)
}

#[derive(Clone, Debug)]
pub struct ProcessRegistry {
    data_dir: PathBuf,
}

impl ProcessRegistry {
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn registry_path(&self) -> PathBuf {
        self.data_dir.join(RUNNING_BENCHES_FILE)
    }

    pub fn load_live_records(&self) -> Result<Vec<RunningBenchRecord>> {
        self.load_records_with_liveness(is_process_alive)
    }

    pub fn load_records_with_liveness(
        &self,
        mut check_alive: impl FnMut(u32) -> bool,
    ) -> Result<Vec<RunningBenchRecord>> {
        let path = self.registry_path();
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let records: Vec<RunningBenchRecord> = match serde_json::from_str(&raw) {
            Ok(parsed) => parsed,
            Err(_) => Vec::new(),
        };

        let original_len = records.len();
        let live: Vec<RunningBenchRecord> = records
            .into_iter()
            .filter(|record| check_alive(record.pgid))
            .collect();

        if live.len() != original_len {
            self.write_records(&live)?;
        }

        Ok(live)
    }

    pub fn register(&self, record: RunningBenchRecord) -> Result<()> {
        let mut records = self.load_live_records()?;
        let normalized_target = canonical_or_owned(&record.bench_path);
        records.retain(|existing| canonical_or_owned(&existing.bench_path) != normalized_target);
        records.push(record);
        self.write_records(&records)
    }

    pub fn unregister(&self, bench_path: &Path) -> Result<Option<RunningBenchRecord>> {
        let mut records = self.load_live_records()?;
        let normalized_target = canonical_or_owned(bench_path);
        let mut removed = None;
        records.retain(|existing| {
            if canonical_or_owned(&existing.bench_path) == normalized_target {
                removed = Some(existing.clone());
                false
            } else {
                true
            }
        });
        if removed.is_some() {
            self.write_records(&records)?;
        }
        Ok(removed)
    }

    pub fn hydrate_benches(
        &self,
        benches: &mut [BenchInfo],
        current_window_id: &str,
    ) -> Result<()> {
        let records = self.load_live_records()?;
        apply_records_to_benches(benches, &records, current_window_id);
        Ok(())
    }

    pub fn stop_window_benches(
        &self,
        window_id: &str,
        grace_timeout: Duration,
    ) -> Result<Vec<PathBuf>> {
        let records = self.load_live_records()?;
        let mut remaining = Vec::new();
        let mut stopped = Vec::new();

        for record in records {
            if record.owner_window_id == window_id {
                stop_process_group(record.pgid, grace_timeout)?;
                stopped.push(record.bench_path);
            } else {
                remaining.push(record);
            }
        }

        if !stopped.is_empty() {
            self.write_records(&remaining)?;
        }

        Ok(stopped)
    }

    fn write_records(&self, records: &[RunningBenchRecord]) -> Result<()> {
        fs::create_dir_all(&self.data_dir)?;
        let serialized = format!("{}\n", serde_json::to_string_pretty(records)?);
        let temp_path = self
            .data_dir
            .join(format!(".running-benches.{}.tmp", uuid::Uuid::new_v4()));
        fs::write(&temp_path, serialized)?;
        fs::rename(&temp_path, self.registry_path())?;
        Ok(())
    }
}

pub fn apply_records_to_benches(
    benches: &mut [BenchInfo],
    records: &[RunningBenchRecord],
    current_window_id: &str,
) {
    for bench in benches {
        let matched = records.iter().find(|record| {
            let record_canonical = canonical_or_owned(&record.bench_path);
            record_canonical == bench.realpath || record_canonical == bench.path
        });

        match matched {
            Some(record) => {
                let is_owner = record.owner_window_id == current_window_id;
                bench.status = match (record.mode, is_owner) {
                    (BenchRunMode::Normal, true) => BenchStatus::Running,
                    (BenchRunMode::Debug, true) => BenchStatus::Debug,
                    (BenchRunMode::Normal, false) => BenchStatus::RunningOtherWindow,
                    (BenchRunMode::Debug, false) => BenchStatus::DebugOtherWindow,
                };
                bench.owner_window_id = Some(record.owner_window_id.clone());
                bench.pgid = Some(record.pgid);
            }
            None => {
                bench.owner_window_id = None;
                if bench.manager == BenchManager::Pilot {
                    if let Some(pid) = read_pilot_bench_pid(&bench.realpath)
                        .filter(|pid| is_process_alive(*pid))
                    {
                        bench.status = BenchStatus::Running;
                        bench.pgid = Some(pid);
                        continue;
                    }
                }
                bench.pgid = None;
                if bench.diagnostic.is_some() {
                    bench.status = BenchStatus::Degraded;
                } else {
                    bench.status = BenchStatus::Stopped;
                }
            }
        }
    }
}

fn canonical_or_owned(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::BenchSource;

    fn sample_bench(path: &Path) -> BenchInfo {
        BenchInfo {
            name: "sample".into(),
            path: path.to_path_buf(),
            realpath: path.to_path_buf(),
            manager: BenchManager::Bench,
            source: BenchSource::ScanRoot,
            status: BenchStatus::Stopped,
            diagnostic: None,
            frappe_branch: None,
            frappe_version: None,
            python_path: None,
            node_path: None,
            node_version_override: None,
            ports: None,
            admin_url: None,
            db_type: None,
            dns_multitenant: true,
            is_slow_wsl_mount: false,
            apps: Vec::new(),
            sites: Vec::new(),
            procfile_processes: Vec::new(),
            port_conflicts: Vec::new(),
            owner_window_id: None,
            pgid: None,
        }
    }

    #[test]
    fn hydrates_own_and_other_window_benches() {
        let mut benches = vec![
            sample_bench(Path::new("/benches/alpha")),
            sample_bench(Path::new("/benches/beta")),
            sample_bench(Path::new("/benches/gamma")),
        ];
        let records = vec![
            RunningBenchRecord {
                bench_path: PathBuf::from("/benches/alpha"),
                pgid: 1001,
                mode: BenchRunMode::Normal,
                owner_window_id: "win-a".into(),
                started_at: "2026-01-01T00:00:00Z".into(),
            },
            RunningBenchRecord {
                bench_path: PathBuf::from("/benches/beta"),
                pgid: 1002,
                mode: BenchRunMode::Debug,
                owner_window_id: "win-b".into(),
                started_at: "2026-01-01T00:00:00Z".into(),
            },
        ];

        apply_records_to_benches(&mut benches, &records, "win-a");
        assert_eq!(benches[0].status, BenchStatus::Running);
        assert_eq!(benches[0].pgid, Some(1001));
        assert_eq!(benches[1].status, BenchStatus::DebugOtherWindow);
        assert_eq!(benches[1].owner_window_id.as_deref(), Some("win-b"));
        assert_eq!(benches[2].status, BenchStatus::Stopped);
    }

    #[test]
    fn bench_lock_prevents_double_acquire_and_releases_on_drop() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let bench_path = temp.path().join("my-bench");
        {
            let _lock = BenchLock::acquire(temp.path(), &bench_path)?;
            let second = BenchLock::acquire(temp.path(), &bench_path);
            assert!(second.is_err());
        }
        let _reacquired = BenchLock::acquire(temp.path(), &bench_path)?;
        Ok(())
    }

    #[test]
    fn prunes_dead_pids_from_registry() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let registry = ProcessRegistry::new(temp.path().to_path_buf());
        registry.write_records(&[
            RunningBenchRecord {
                bench_path: PathBuf::from("/benches/alive"),
                pgid: 42,
                mode: BenchRunMode::Normal,
                owner_window_id: "win-1".into(),
                started_at: "2026-01-01T00:00:00Z".into(),
            },
            RunningBenchRecord {
                bench_path: PathBuf::from("/benches/dead"),
                pgid: 99,
                mode: BenchRunMode::Debug,
                owner_window_id: "win-1".into(),
                started_at: "2026-01-01T00:00:00Z".into(),
            },
        ])?;

        let live = registry.load_records_with_liveness(|pid| pid == 42)?;
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].pgid, 42);
        Ok(())
    }
}
