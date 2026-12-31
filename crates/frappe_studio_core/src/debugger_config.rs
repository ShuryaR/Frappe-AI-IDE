use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use serde_json::{Map, Value, json};

use crate::types::BenchInfo;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedDebugConfig {
    pub config_path: PathBuf,
    pub label: String,
    pub webserver_port: u16,
}

pub fn debug_config_label(bench_name: &str) -> String {
    format!("Frappe: Debug {bench_name}")
}

/// Non-destructively writes or updates a `Debugpy` launch entry for `bench` inside
/// `<target_dir>/.zed/debug.json`, preserving all unrelated user debug configurations.
pub fn generate_zed_debug_config(
    bench: &BenchInfo,
    target_dir: &Path,
) -> Result<GeneratedDebugConfig> {
    let webserver_port = bench
        .ports
        .map(|block| block.webserver_port)
        .unwrap_or(8000);
    let python = bench
        .python_path
        .clone()
        .unwrap_or_else(|| bench.path.join("env/bin/python"));
    let frappe_app_py = bench.path.join("apps/frappe/frappe/utils/bench_helper.py");
    let sites_dir = bench.path.join("sites");
    let label = debug_config_label(&bench.name);

    let entry = json!({
        "label": label,
        "adapter": "Debugpy",
        "request": "launch",
        "python": python.to_string_lossy(),
        "program": frappe_app_py.to_string_lossy(),
        "args": [
            "frappe",
            "serve",
            "--port",
            webserver_port.to_string(),
            "--noreload",
            "--nothreading"
        ],
        "cwd": sites_dir.to_string_lossy(),
        "env": {
            "DEV_SERVER": "1",
            "FRAPPE_DOCKER_BUILD": "1"
        },
        "justMyCode": false
    });

    let zed_dir = target_dir.join(".zed");
    fs::create_dir_all(&zed_dir)?;
    let config_path = zed_dir.join("debug.json");

    let mut entries = read_existing_debug_entries(&config_path)?;
    if let Some(existing) = entries.iter_mut().find(|item| {
        item.get("label")
            .and_then(Value::as_str)
            .is_some_and(|existing_label| existing_label == label)
    }) {
        *existing = entry;
    } else {
        entries.push(entry);
    }

    let serialized = format!("{}\n", serde_json::to_string_pretty(&entries)?);
    let temp_path = zed_dir.join(format!(".debug.{}.tmp", uuid::Uuid::new_v4()));
    fs::write(&temp_path, serialized)?;
    fs::rename(&temp_path, &config_path)?;

    Ok(GeneratedDebugConfig {
        config_path,
        label,
        webserver_port,
    })
}

fn read_existing_debug_entries(config_path: &Path) -> Result<Vec<Value>> {
    if !config_path.is_file() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let cleaned = strip_json_line_comments(trimmed);
    let parsed: Value = serde_json::from_str(&cleaned)
        .with_context(|| format!("parsing existing {}", config_path.display()))?;
    ensure!(
        parsed.is_array(),
        "{} must contain a JSON array of debug configurations",
        config_path.display()
    );
    Ok(parsed.as_array().cloned().unwrap_or_default())
}

fn strip_json_line_comments(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for line in input.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            continue;
        }
        output.push_str(line);
        output.push('\n');
    }
    output
}

pub fn build_context_server_entry(mcp_binary_path: &Path) -> Map<String, Value> {
    let mut entry = Map::new();
    entry.insert(
        "command".to_string(),
        Value::String(mcp_binary_path.to_string_lossy().into_owned()),
    );
    entry.insert("args".to_string(), json!([]));
    entry.insert("env".to_string(), json!({}));
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BenchManager, BenchSource, BenchStatus, PortBlock};

    fn sample_bench(root: &Path) -> BenchInfo {
        BenchInfo {
            name: "erp-dev".into(),
            path: root.to_path_buf(),
            realpath: root.to_path_buf(),
            manager: BenchManager::Bench,
            source: BenchSource::Workspace,
            status: BenchStatus::Stopped,
            diagnostic: None,
            frappe_branch: Some("version-16".into()),
            frappe_version: Some("16.0.0".into()),
            python_path: Some(root.join("env/bin/python")),
            node_path: None,
            node_version_override: None,
            ports: Some(PortBlock {
                webserver_port: 8002,
                socketio_port: 9002,
                redis_queue_port: 11002,
                redis_cache_port: 13002,
            }),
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
    fn merges_debugpy_config_without_clobbering_existing_entries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let zed_dir = temp.path().join(".zed");
        fs::create_dir_all(&zed_dir)?;
        fs::write(
            zed_dir.join("debug.json"),
            r#"[
  {
    "label": "Existing Rust Debug",
    "adapter": "CodeLLDB",
    "request": "launch"
  }
]"#,
        )?;

        let bench = sample_bench(temp.path());
        let first = generate_zed_debug_config(&bench, temp.path())?;
        assert_eq!(first.label, "Frappe: Debug erp-dev");
        assert_eq!(first.webserver_port, 8002);

        // Calling twice should update in-place rather than duplicate.
        let _second = generate_zed_debug_config(&bench, temp.path())?;

        let raw = fs::read_to_string(&first.config_path)?;
        let entries: Vec<Value> = serde_json::from_str(&raw)?;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["label"], "Existing Rust Debug");
        assert_eq!(entries[1]["label"], "Frappe: Debug erp-dev");
        assert_eq!(entries[1]["adapter"], "Debugpy");
        assert_eq!(entries[1]["args"][3], "8002");
        assert_eq!(entries[1]["env"]["DEV_SERVER"], "1");
        Ok(())
    }
}
