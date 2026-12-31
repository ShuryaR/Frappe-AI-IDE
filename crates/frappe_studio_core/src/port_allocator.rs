use std::collections::HashSet;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use chrono::Utc;

use crate::types::{BenchInfo, PortBlock, ReassignPortsResult};

const BASE_WEBSERVER_PORT: u16 = 8000;
const BASE_SOCKETIO_PORT: u16 = 9000;
const BASE_REDIS_QUEUE_PORT: u16 = 11000;
const BASE_REDIS_CACHE_PORT: u16 = 13000;
const MAX_PORT_SLOT: u16 = 1000;

pub fn slot_to_port_block(slot: u16) -> Result<PortBlock> {
    ensure!(
        slot < MAX_PORT_SLOT,
        "Port slot must be between 0 and {}, received {slot}.",
        MAX_PORT_SLOT - 1
    );
    Ok(PortBlock {
        webserver_port: BASE_WEBSERVER_PORT + slot,
        socketio_port: BASE_SOCKETIO_PORT + slot,
        redis_queue_port: BASE_REDIS_QUEUE_PORT + slot,
        redis_cache_port: BASE_REDIS_CACHE_PORT + slot,
    })
}

pub fn default_is_port_free(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

pub fn allocate_free_port_block(
    existing_benches: &[BenchInfo],
    mut is_port_free: impl FnMut(u16) -> bool,
) -> Result<PortBlock> {
    let mut claimed = HashSet::new();
    for bench in existing_benches {
        if let Some(ports) = bench.ports {
            for port in port_values(ports) {
                claimed.insert(port);
            }
        }
    }

    for slot in 0..MAX_PORT_SLOT {
        let block = slot_to_port_block(slot)?;
        let ports = port_values(block);
        if ports.iter().any(|port| claimed.contains(port)) {
            continue;
        }
        if ports.iter().all(|&port| is_port_free(port)) {
            return Ok(block);
        }
    }

    bail!("No free Frappe port block available.")
}

pub fn detect_port_conflicts(
    target: &BenchInfo,
    all_benches: &[BenchInfo],
    mut is_port_free: Option<&mut dyn FnMut(u16) -> bool>,
) -> Vec<String> {
    let Some(target_ports) = target.ports else {
        return Vec::new();
    };

    let mut conflicts = Vec::new();
    for (label, target_port) in labeled_ports(target_ports) {
        for other in all_benches {
            if other.realpath == target.realpath || other.path == target.path {
                continue;
            }
            let Some(other_ports) = other.ports else {
                continue;
            };
            for (other_label, other_port) in labeled_ports(other_ports) {
                if other_port == target_port {
                    conflicts.push(format!(
                        "Port {target_port} ({label}) conflicts with bench \"{}\" ({other_label}).",
                        other.name
                    ));
                }
            }
        }
    }

    if !target.status.is_running() {
        if let Some(check) = is_port_free.as_deref_mut() {
            for (label, target_port) in labeled_ports(target_ports) {
                if !check(target_port) {
                    conflicts.push(format!(
                        "Port {target_port} ({label}) is already in use by another process."
                    ));
                }
            }
        }
    }

    conflicts
}

/// Writes a port block + `dns_multitenant: true` into `common_site_config.json`, optionally
/// creating timestamped `.bak` backups of `common_site_config.json` and `Procfile` first,
/// then invokes `setup redis` and `setup procfile --yes`.
pub fn apply_port_block_to_bench(
    bench_path: &Path,
    block: PortBlock,
    backup_existing: bool,
    mut run_bench: impl FnMut(&[&str]) -> Result<()>,
) -> Result<ReassignPortsResult> {
    let sites_dir = bench_path.join("sites");
    let config_path = sites_dir.join("common_site_config.json");
    let procfile_path = bench_path.join("Procfile");

    let mut config = read_config_object(&config_path)?;
    let backups = if backup_existing {
        create_timestamped_backups(&[&config_path, &procfile_path])?
    } else {
        Vec::new()
    };

    config.insert(
        "webserver_port".into(),
        serde_json::Value::from(block.webserver_port),
    );
    config.insert(
        "socketio_port".into(),
        serde_json::Value::from(block.socketio_port),
    );
    config.insert(
        "redis_queue".into(),
        serde_json::Value::from(format!("redis://127.0.0.1:{}", block.redis_queue_port)),
    );
    config.insert(
        "redis_cache".into(),
        serde_json::Value::from(format!("redis://127.0.0.1:{}", block.redis_cache_port)),
    );
    config.insert("dns_multitenant".into(), serde_json::Value::Bool(true));

    fs::create_dir_all(&sites_dir)?;
    let serialized = format!("{}\n", serde_json::to_string_pretty(&config)?);
    let temp_path = sites_dir.join(format!(".common_site_config.{}.tmp", uuid::Uuid::new_v4()));
    fs::write(&temp_path, serialized)?;
    fs::rename(&temp_path, &config_path)?;

    run_bench(&["setup", "redis"])?;
    run_bench(&["setup", "procfile", "--yes"])?;

    Ok(ReassignPortsResult { backups, block })
}

fn read_config_object(
    config_path: &Path,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    if !config_path.exists() {
        return Ok(serde_json::Map::new());
    }
    let raw = fs::read_to_string(config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let parsed: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("parsing {}", config_path.display()))?;
    parsed
        .as_object()
        .cloned()
        .context("common_site_config.json must be a JSON object")
}

fn create_timestamped_backups(paths: &[&Path]) -> Result<Vec<PathBuf>> {
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
    let mut backups = Vec::new();
    for path in paths {
        if !path.is_file() {
            continue;
        }
        let mut backup = path.as_os_str().to_os_string();
        backup.push(format!(".{stamp}.bak"));
        let backup_path = PathBuf::from(backup);
        fs::copy(path, &backup_path)?;
        backups.push(backup_path);
    }
    Ok(backups)
}

fn port_values(block: PortBlock) -> [u16; 4] {
    [
        block.webserver_port,
        block.socketio_port,
        block.redis_queue_port,
        block.redis_cache_port,
    ]
}

fn labeled_ports(block: PortBlock) -> [(&'static str, u16); 4] {
    [
        ("webserver", block.webserver_port),
        ("socketio", block.socketio_port),
        ("redis_queue", block.redis_queue_port),
        ("redis_cache", block.redis_cache_port),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BenchManager, BenchSource, BenchStatus};

    fn fake_bench(name: &str, ports: PortBlock) -> BenchInfo {
        BenchInfo {
            name: name.into(),
            path: PathBuf::from(format!("/benches/{name}")),
            realpath: PathBuf::from(format!("/benches/{name}")),
            manager: BenchManager::Bench,
            source: BenchSource::ScanRoot,
            status: BenchStatus::Stopped,
            diagnostic: None,
            frappe_branch: None,
            frappe_version: None,
            python_path: None,
            node_path: None,
            node_version_override: None,
            ports: Some(ports),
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
    fn allocates_lowest_unclaimed_and_free_slot() -> Result<()> {
        let existing = vec![fake_bench("b0", slot_to_port_block(0)?)];
        // Pretend slot 1's webserver port 8001 is busy on localhost.
        let allocated = allocate_free_port_block(&existing, |port| port != 8001)?;
        assert_eq!(allocated, slot_to_port_block(2)?);
        Ok(())
    }

    #[test]
    fn applies_port_block_with_backups() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::create_dir_all(temp.path().join("sites"))?;
        fs::write(
            temp.path().join("sites/common_site_config.json"),
            r#"{"webserver_port": 8000}"#,
        )?;
        fs::write(temp.path().join("Procfile"), "web: bench serve\n")?;

        let mut ran = Vec::new();
        let result = apply_port_block_to_bench(
            temp.path(),
            slot_to_port_block(3)?,
            true,
            |args| {
                ran.push(args.join(" "));
                Ok(())
            },
        )?;
        assert_eq!(result.backups.len(), 2);
        assert_eq!(ran, ["setup redis", "setup procfile --yes"]);
        let updated: serde_json::Value = serde_json::from_str(&fs::read_to_string(
            temp.path().join("sites/common_site_config.json"),
        )?)?;
        assert_eq!(updated["webserver_port"], 8003);
        assert_eq!(updated["redis_cache"], "redis://127.0.0.1:13003");
        assert_eq!(updated["dns_multitenant"], true);
        Ok(())
    }
}
