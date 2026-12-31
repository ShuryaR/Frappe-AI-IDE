use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::pilot::{locate_pilot, parse_pilot_bench_toml};
use crate::types::{
    AppInfo, BenchInfo, BenchManager, BenchSource, BenchStatus, PortBlock, SiteAppsStatus, SiteInfo,
};

const IGNORED_SITE_ENTRIES: &[&str] = &[
    "assets",
    "apps.txt",
    "currentsite.txt",
    "common_site_config.json",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoverBenchesOptions {
    pub workspace_folders: Vec<PathBuf>,
    pub scan_roots: Vec<PathBuf>,
    pub manual_benches: Vec<PathBuf>,
    pub pilot_benches_dir: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedProcfile {
    pub processes: Vec<String>,
    pub pinned_node_path: Option<PathBuf>,
}

pub fn parse_procfile(content: &str) -> ParsedProcfile {
    let mut processes = Vec::new();
    let mut commands = HashMap::new();

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((name, raw_command)) = trimmed.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let command = raw_command.trim();
        if name.is_empty()
            || command.is_empty()
            || !name
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "_.-".contains(character))
        {
            continue;
        }
        processes.push(name.to_string());
        commands.insert(name.to_string(), command.to_string());
    }

    let pinned_node_path = commands
        .get("socketio")
        .and_then(|command| extract_node_path_from_command(command))
        .or_else(|| {
            commands
                .get("watch")
                .and_then(|command| extract_node_path_from_command(command))
        });

    ParsedProcfile {
        processes,
        pinned_node_path,
    }
}

fn extract_node_path_from_command(command: &str) -> Option<PathBuf> {
    let first_token = command.split_whitespace().next()?;
    let trimmed = first_token.trim_matches(|character| character == '"' || character == '\'');
    let path = Path::new(trimmed);
    if path.is_absolute() && path.file_name().and_then(|name| name.to_str()) == Some("node") {
        Some(path.to_path_buf())
    } else {
        None
    }
}

pub fn is_slow_wsl_mount(target_path: &Path) -> bool {
    let text = target_path.to_string_lossy();
    let Some(rest) = text.strip_prefix("/mnt/") else {
        return false;
    };
    let mut chars = rest.chars();
    let Some(drive) = chars.next() else {
        return false;
    };
    drive.is_ascii_alphabetic() && matches!(chars.next(), None | Some('/'))
}

pub fn expand_home(path: &Path, home_dir: Option<&Path>) -> PathBuf {
    let Some(home) = home_dir else {
        return path.to_path_buf();
    };
    let text = path.to_string_lossy();
    if text == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = text.strip_prefix("~/") {
        return home.join(rest);
    }
    path.to_path_buf()
}

pub fn inspect_bench(bench_path: &Path, source: BenchSource) -> Option<BenchInfo> {
    if !bench_path.is_dir() {
        return None;
    }

    let bench_toml_path = bench_path.join("bench.toml");
    let is_pilot = bench_toml_path.is_file();

    let sites_dir = bench_path.join("sites");
    let frappe_dir = bench_path.join("apps").join("frappe");
    let procfile_path = bench_path.join("Procfile");
    let env_dir = bench_path.join("env");

    let has_sites = sites_dir.is_dir();
    let has_frappe = frappe_dir.is_dir();
    let has_procfile = procfile_path.is_file();
    let has_env = env_dir.is_dir() || bench_path.join(".venv").is_dir();

    if !is_pilot && (!has_sites || (!has_frappe && !has_procfile && !has_env)) {
        return None;
    }

    let realpath = fs::canonicalize(bench_path).unwrap_or_else(|_| bench_path.to_path_buf());
    let mut diagnostics = Vec::new();

    let pilot_toml = if is_pilot {
        match fs::read_to_string(&bench_toml_path)
            .ok()
            .map(|raw| parse_pilot_bench_toml(&raw))
        {
            Some(Ok(parsed)) => Some(parsed),
            Some(Err(error)) => {
                diagnostics.push(format!("Malformed bench.toml: {error}"));
                None
            }
            None => None,
        }
    } else {
        None
    };

    if is_pilot {
        if !has_sites && !has_env {
            diagnostics.push(
                "Uninitialized Pilot bench (run Initialize or Start to launch Setup Wizard)"
                    .to_string(),
            );
        }
    } else if !has_env {
        diagnostics.push("Missing env/ directory (incomplete bench init)".to_string());
    }

    let python_path = resolve_python_path(bench_path);
    let parsed_procfile = fs::read_to_string(&procfile_path)
        .ok()
        .map(|text| parse_procfile(&text))
        .unwrap_or_default();

    let common_config = read_common_site_config(&sites_dir.join("common_site_config.json"));
    if let Some(error) = common_config.error {
        diagnostics.push(error);
    }

    let apps = read_apps(bench_path, &sites_dir);
    let (sites, site_errors) = read_sites(&sites_dir);
    diagnostics.extend(site_errors);

    let frappe_app = apps.iter().find(|app| app.name == "frappe");
    let status = if diagnostics.is_empty() {
        BenchStatus::Stopped
    } else {
        BenchStatus::Degraded
    };

    let name = bench_path
        .file_name()
        .and_then(|value| value.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| bench_path.display().to_string());

    let manager = if is_pilot {
        BenchManager::Pilot
    } else {
        BenchManager::Bench
    };
    let ports = common_config
        .ports
        .or_else(|| pilot_toml.as_ref().and_then(|parsed| parsed.ports));
    let frappe_branch = frappe_app
        .and_then(|app| app.branch.clone())
        .or_else(|| pilot_toml.as_ref().and_then(|parsed| parsed.frappe_branch.clone()));
    let admin_url = pilot_toml.as_ref().and_then(|parsed| parsed.admin_url.clone());
    let db_type = pilot_toml.as_ref().and_then(|parsed| parsed.db_type.clone());

    Some(BenchInfo {
        name,
        path: bench_path.to_path_buf(),
        realpath: realpath.clone(),
        manager,
        source,
        status,
        diagnostic: (!diagnostics.is_empty()).then(|| diagnostics.join("; ")),
        frappe_branch,
        frappe_version: frappe_app.and_then(|app| app.version.clone()),
        python_path,
        node_path: parsed_procfile.pinned_node_path,
        node_version_override: None,
        ports,
        admin_url,
        db_type,
        dns_multitenant: if is_pilot { true } else { common_config.dns_multitenant },
        is_slow_wsl_mount: is_slow_wsl_mount(bench_path) || is_slow_wsl_mount(&realpath),
        apps,
        sites,
        procfile_processes: parsed_procfile.processes,
        port_conflicts: Vec::new(),
        owner_window_id: None,
        pgid: None,
    })
}

pub fn discover_benches(options: &DiscoverBenchesOptions) -> Vec<BenchInfo> {
    let default_home = std::env::var_os("HOME").map(PathBuf::from);
    let home = options.home_dir.as_deref().or(default_home.as_deref());
    let mut seen_realpaths = HashSet::new();
    let mut benches = Vec::new();

    let mut add_if_unique = |bench: Option<BenchInfo>| {
        if let Some(bench) = bench {
            if seen_realpaths.insert(bench.realpath.clone()) {
                benches.push(bench);
            }
        }
    };

    for folder in &options.workspace_folders {
        let expanded = expand_home(folder, home);
        add_if_unique(find_enclosing_bench(&expanded));
    }

    let pilot_dir = options
        .pilot_benches_dir
        .clone()
        .or_else(|| locate_pilot().and_then(|install| install.benches_dir));
    if let Some(pilot_benches_dir) = pilot_dir {
        let expanded = expand_home(&pilot_benches_dir, home);
        if let Ok(entries) = fs::read_dir(&expanded) {
            let mut subdirs: Vec<PathBuf> = entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect();
            subdirs.sort();
            for subdir in subdirs {
                add_if_unique(inspect_bench(&subdir, BenchSource::Pilot));
            }
        }
    }

    for root in &options.scan_roots {
        let expanded = expand_home(root, home);
        if let Ok(entries) = fs::read_dir(&expanded) {
            let mut subdirs: Vec<PathBuf> = entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect();
            subdirs.sort();
            for subdir in subdirs {
                add_if_unique(inspect_bench(&subdir, BenchSource::ScanRoot));
            }
        }
    }

    for manual in &options.manual_benches {
        let expanded = expand_home(manual, home);
        add_if_unique(inspect_bench(&expanded, BenchSource::Manual));
    }

    benches
}

fn find_enclosing_bench(start_dir: &Path) -> Option<BenchInfo> {
    let mut current = start_dir.to_path_buf();
    loop {
        if let Some(bench) = inspect_bench(&current, BenchSource::Workspace) {
            return Some(bench);
        }
        if !current.pop() {
            return None;
        }
    }
}

fn resolve_python_path(bench_path: &Path) -> Option<PathBuf> {
    for env_subdir in ["env", ".venv"] {
        for candidate in ["python", "python3"] {
            let full_path = bench_path.join(env_subdir).join("bin").join(candidate);
            if full_path.is_file() {
                return Some(full_path);
            }
        }
    }
    None
}

struct CommonSiteConfig {
    ports: Option<PortBlock>,
    dns_multitenant: bool,
    error: Option<String>,
}

fn read_common_site_config(config_path: &Path) -> CommonSiteConfig {
    let Ok(raw) = fs::read_to_string(config_path) else {
        return CommonSiteConfig {
            ports: None,
            dns_multitenant: false,
            error: None,
        };
    };

    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(error) => {
            return CommonSiteConfig {
                ports: None,
                dns_multitenant: false,
                error: Some(format!(
                    "Malformed JSON in sites/common_site_config.json: {error}"
                )),
            };
        }
    };

    let Some(object) = parsed.as_object() else {
        return CommonSiteConfig {
            ports: None,
            dns_multitenant: false,
            error: Some("Invalid sites/common_site_config.json: expected a JSON object".into()),
        };
    };

    let webserver_port = object.get("webserver_port").and_then(parse_port_value);
    let socketio_port = object.get("socketio_port").and_then(parse_port_value);
    let redis_queue_port = object.get("redis_queue").and_then(parse_port_value);
    let redis_cache_port = object.get("redis_cache").and_then(parse_port_value);

    let ports = match (
        webserver_port,
        socketio_port,
        redis_queue_port,
        redis_cache_port,
    ) {
        (Some(webserver_port), Some(socketio_port), Some(redis_queue_port), Some(redis_cache_port)) => {
            Some(PortBlock {
                webserver_port,
                socketio_port,
                redis_queue_port,
                redis_cache_port,
            })
        }
        _ => None,
    };

    let dns_multitenant = object
        .get("dns_multitenant")
        .and_then(|value| match value {
            serde_json::Value::Bool(flag) => Some(*flag),
            serde_json::Value::Number(number) => number.as_u64().map(|n| n != 0),
            _ => None,
        })
        .unwrap_or(false);

    CommonSiteConfig {
        ports,
        dns_multitenant,
        error: None,
    }
}

fn parse_port_value(value: &serde_json::Value) -> Option<u16> {
    match value {
        serde_json::Value::Number(number) => u16::try_from(number.as_u64()?).ok(),
        serde_json::Value::String(text) => {
            let trimmed = text.trim();
            if let Ok(port) = trimmed.parse::<u16>() {
                return Some(port);
            }
            // Handles redis URLs like `redis://127.0.0.1:13000` or `redis://localhost:11000/0`.
            let after_colon = trimmed.rsplit(':').next()?;
            let digits: String = after_colon
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect();
            digits.parse::<u16>().ok()
        }
        _ => None,
    }
}

fn read_apps(bench_path: &Path, sites_dir: &Path) -> Vec<AppInfo> {
    let apps_txt: HashSet<String> = fs::read_to_string(sites_dir.join("apps.txt"))
        .ok()
        .map(|content| {
            content
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let apps_dir = bench_path.join("apps");
    let Ok(entries) = fs::read_dir(&apps_dir) else {
        return Vec::new();
    };

    let mut apps = Vec::new();
    for entry in entries.filter_map(|entry| entry.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let branch = read_git_branch(&path);
        let version = read_app_version(&path, &name);
        let is_in_apps_txt = apps_txt.contains(&name);
        apps.push(AppInfo {
            name,
            path,
            branch,
            version,
            is_in_apps_txt,
        });
    }
    apps.sort_by(|left, right| left.name.cmp(&right.name));
    apps
}

fn read_git_branch(repo_dir: &Path) -> Option<String> {
    let head = fs::read_to_string(repo_dir.join(".git").join("HEAD")).ok()?;
    let trimmed = head.trim();
    if let Some(branch) = trimmed.strip_prefix("ref: refs/heads/") {
        Some(branch.to_string())
    } else if !trimmed.is_empty() {
        Some(trimmed.chars().take(12).collect())
    } else {
        None
    }
}

fn read_app_version(app_dir: &Path, app_name: &str) -> Option<String> {
    let init_path = app_dir.join(app_name).join("__init__.py");
    let content = fs::read_to_string(init_path).ok()?;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("__version__") {
            let value = rest.trim().strip_prefix('=')?.trim();
            let unquoted = value.trim_matches(|character| character == '"' || character == '\'');
            if !unquoted.is_empty() {
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

fn read_sites(sites_dir: &Path) -> (Vec<SiteInfo>, Vec<String>) {
    let Ok(entries) = fs::read_dir(sites_dir) else {
        return (Vec::new(), Vec::new());
    };

    let mut sites = Vec::new();
    let mut errors = Vec::new();

    for entry in entries.filter_map(|entry| entry.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') || IGNORED_SITE_ENTRIES.contains(&name.as_str()) {
            continue;
        }
        let config_path = path.join("site_config.json");
        if !config_path.is_file() {
            continue;
        }
        let developer_mode = match fs::read_to_string(&config_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        {
            Some(value) => value
                .get("developer_mode")
                .and_then(|flag| match flag {
                    serde_json::Value::Bool(b) => Some(*b),
                    serde_json::Value::Number(n) => n.as_u64().map(|v| v != 0),
                    _ => None,
                })
                .unwrap_or(false),
            None => {
                errors.push(format!("Malformed JSON in sites/{name}/site_config.json"));
                false
            }
        };
        sites.push(SiteInfo {
            name,
            path,
            developer_mode,
            installed_apps: None,
            apps_status: SiteAppsStatus::Idle,
            apps_error: None,
        });
    }

    sites.sort_by(|left, right| left.name.cmp(&right.name));
    (sites, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_procfile_processes_and_pinned_node() {
        let procfile = r#"
# comment
redis_cache: redis-server config/redis_cache.conf
redis_queue: redis-server config/redis_queue.conf
web: bench serve --port 8001
socketio: /home/u/.local/share/fnm/node-versions/v24.0.0/installation/bin/node apps/frappe/socketio.js
watch: bench watch
"#;
        let parsed = parse_procfile(procfile);
        assert_eq!(
            parsed.processes,
            ["redis_cache", "redis_queue", "web", "socketio", "watch"]
        );
        assert_eq!(
            parsed.pinned_node_path.as_deref(),
            Some(Path::new(
                "/home/u/.local/share/fnm/node-versions/v24.0.0/installation/bin/node"
            ))
        );
    }

    #[test]
    fn detects_slow_wsl_mounts() {
        assert!(is_slow_wsl_mount(Path::new("/mnt/c/Users/dev/bench")));
        assert!(is_slow_wsl_mount(Path::new("/mnt/D")));
        assert!(!is_slow_wsl_mount(Path::new("/home/dev/frappe-bench")));
        assert!(!is_slow_wsl_mount(Path::new("/mnt/data/bench")));
    }

    #[test]
    fn discovers_bench_upward_from_app_and_deduplicates() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let bench = temp.path().join("my-bench");
        fs::create_dir_all(bench.join("sites/demo.localhost"))?;
        fs::create_dir_all(bench.join("apps/frappe/frappe"))?;
        fs::create_dir_all(bench.join("apps/frappe/.git"))?;
        fs::create_dir_all(bench.join("apps/custom_app"))?;
        fs::create_dir_all(bench.join("env/bin"))?;
        fs::write(bench.join("env/bin/python"), "")?;
        fs::write(bench.join("apps/frappe/.git/HEAD"), "ref: refs/heads/version-16\n")?;
        fs::write(
            bench.join("apps/frappe/frappe/__init__.py"),
            "__version__ = '16.0.0-dev'\n",
        )?;
        fs::write(bench.join("sites/apps.txt"), "frappe\ncustom_app\n")?;
        fs::write(
            bench.join("sites/common_site_config.json"),
            r#"{"webserver_port": 8001, "socketio_port": 9001, "redis_queue": "redis://127.0.0.1:11001", "redis_cache": "redis://127.0.0.1:13001", "dns_multitenant": true}"#,
        )?;
        fs::write(
            bench.join("sites/demo.localhost/site_config.json"),
            r#"{"developer_mode": 1}"#,
        )?;

        let discovered = discover_benches(&DiscoverBenchesOptions {
            workspace_folders: vec![bench.join("apps/custom_app")],
            scan_roots: vec![temp.path().to_path_buf()],
            manual_benches: vec![bench.clone()],
            pilot_benches_dir: Some(temp.path().join("no-pilot")),
            home_dir: None,
        });

        assert_eq!(discovered.len(), 1);
        let found = &discovered[0];
        assert_eq!(found.name, "my-bench");
        assert_eq!(found.manager, BenchManager::Bench);
        assert_eq!(found.source, BenchSource::Workspace);
        assert_eq!(found.status, BenchStatus::Stopped);
        assert_eq!(found.frappe_branch.as_deref(), Some("version-16"));
        assert_eq!(found.frappe_version.as_deref(), Some("16.0.0-dev"));
        assert!(found.dns_multitenant);
        assert_eq!(
            found.ports,
            Some(PortBlock {
                webserver_port: 8001,
                socketio_port: 9001,
                redis_queue_port: 11001,
                redis_cache_port: 13001,
            })
        );
        assert_eq!(found.sites.len(), 1);
        assert!(found.sites[0].developer_mode);
        assert_eq!(found.apps.len(), 2);
        Ok(())
    }

    #[test]
    fn discovers_pilot_benches_from_bench_toml() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let pilot_benches = temp.path().join("pilot-benches");
        let bench = pilot_benches.join("dev-main");
        fs::create_dir_all(&bench)?;
        fs::write(
            bench.join("bench.toml"),
            r#"
[bench]
name = "dev-main"
python = "3.14"
http_port = 8020
socketio_port = 9020
db_type = "mariadb"

[[apps]]
name = "frappe"
repo = "https://github.com/frappe/frappe"
branch = "version-16"

[redis]
cache_port = 13020
queue_port = 11020

[admin]
port = 8022
"#,
        )?;

        let discovered = discover_benches(&DiscoverBenchesOptions {
            workspace_folders: Vec::new(),
            scan_roots: Vec::new(),
            manual_benches: Vec::new(),
            pilot_benches_dir: Some(pilot_benches),
            home_dir: None,
        });

        assert_eq!(discovered.len(), 1);
        let found = &discovered[0];
        assert_eq!(found.name, "dev-main");
        assert_eq!(found.manager, BenchManager::Pilot);
        assert_eq!(found.source, BenchSource::Pilot);
        assert_eq!(found.frappe_branch.as_deref(), Some("version-16"));
        assert_eq!(found.db_type.as_deref(), Some("mariadb"));
        assert_eq!(found.admin_url.as_deref(), Some("http://127.0.0.1:8022"));
        assert_eq!(
            found.ports,
            Some(PortBlock {
                webserver_port: 8020,
                socketio_port: 9020,
                redis_queue_port: 11020,
                redis_cache_port: 13020,
            })
        );
        assert!(found.diagnostic.is_some());
        Ok(())
    }
}
