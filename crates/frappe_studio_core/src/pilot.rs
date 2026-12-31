use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::types::{BenchInfo, PortBlock};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PilotInstallation {
    pub executable: PathBuf,
    pub benches_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PilotBenchToml {
    pub name: Option<String>,
    pub python: Option<String>,
    pub db_type: Option<String>,
    pub frappe_branch: Option<String>,
    pub ports: Option<PortBlock>,
    pub admin_url: Option<String>,
}

pub fn locate_pilot() -> Option<PilotInstallation> {
    let mut candidate_dirs: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        candidate_dirs.extend(std::env::split_paths(&path_var));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for extra in [home.join("pilot/bin"), home.join(".local/bin")] {
            if !candidate_dirs.contains(&extra) {
                candidate_dirs.push(extra);
            }
        }
    }

    let mut fallback: Option<PilotInstallation> = None;
    for dir in candidate_dirs {
        let exe = dir.join("pilot");
        if !exe.is_file() {
            continue;
        }
        let resolved = fs::canonicalize(&exe).unwrap_or_else(|_| exe.clone());
        let benches_candidate = resolved
            .parent()
            .and_then(Path::parent)
            .map(|root| root.join("benches"));

        if let Some(benches_dir) = benches_candidate.filter(|path| path.is_dir()) {
            let canonical_benches = fs::canonicalize(&benches_dir).unwrap_or(benches_dir);
            return Some(PilotInstallation {
                executable: exe,
                benches_dir: Some(canonical_benches),
            });
        }

        if fallback.is_none() {
            let home_benches = std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join("pilot/benches"))
                .filter(|path| path.is_dir())
                .map(|path| fs::canonicalize(&path).unwrap_or(path));
            let inferred_benches = home_benches.or_else(|| {
                resolved
                    .parent()
                    .and_then(Path::parent)
                    .map(|root| root.join("benches"))
            });
            fallback = Some(PilotInstallation {
                executable: exe,
                benches_dir: inferred_benches,
            });
        }
    }

    fallback
}

pub fn default_pilot_benches_dir(home_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(install) = locate_pilot() {
        if let Some(dir) = install.benches_dir {
            return Some(dir);
        }
    }
    home_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .map(|home| home.join("pilot/benches"))
}

pub fn pilot_command_target(
    bench: &BenchInfo,
    assume_yes: bool,
) -> (String, Vec<String>, PathBuf) {
    let install = locate_pilot();
    let program = install
        .as_ref()
        .map(|found| found.executable.to_string_lossy().into_owned())
        .unwrap_or_else(|| "pilot".to_string());

    let mut prefix = Vec::new();
    if assume_yes {
        prefix.push("--yes".to_string());
    }

    let in_pilot_benches = install
        .as_ref()
        .and_then(|found| found.benches_dir.as_ref())
        .is_some_and(|benches_dir| {
            let canonical_benches =
                fs::canonicalize(benches_dir).unwrap_or_else(|_| benches_dir.clone());
            bench.realpath.parent() == Some(canonical_benches.as_path())
        });

    if in_pilot_benches {
        prefix.push("-b".to_string());
        prefix.push(bench.name.clone());
        let cwd = install
            .and_then(|found| found.benches_dir)
            .unwrap_or_else(|| bench.path.clone());
        (program, prefix, cwd)
    } else {
        (program, prefix, bench.path.clone())
    }
}

pub fn read_pilot_bench_pid(bench_path: &Path) -> Option<u32> {
    let raw = fs::read_to_string(bench_path.join("pids/bench.pid")).ok()?;
    let pid = raw.trim().parse::<u32>().ok()?;
    (pid > 0).then_some(pid)
}

pub fn parse_pilot_bench_toml(content: &str) -> Result<PilotBenchToml> {
    let value: toml::Value = toml::from_str(content).context("parsing bench.toml")?;
    let bench_table = value.get("bench").and_then(toml::Value::as_table);

    let name = bench_table
        .and_then(|table| table.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::to_string);
    let python = bench_table
        .and_then(|table| table.get("python"))
        .and_then(toml::Value::as_str)
        .map(str::to_string);
    let db_type = bench_table
        .and_then(|table| table.get("db_type"))
        .and_then(toml::Value::as_str)
        .map(str::to_string);

    let http_port = bench_table
        .and_then(|table| table.get("http_port"))
        .and_then(parse_toml_u16)
        .unwrap_or(8000);
    let socketio_port = bench_table
        .and_then(|table| table.get("socketio_port"))
        .and_then(parse_toml_u16)
        .unwrap_or(9000);

    let redis_table = value.get("redis").and_then(toml::Value::as_table);
    let redis_cache_port = redis_table
        .and_then(|table| table.get("cache_port"))
        .and_then(parse_toml_u16)
        .unwrap_or(13000);
    let redis_queue_port = redis_table
        .and_then(|table| table.get("queue_port"))
        .and_then(parse_toml_u16)
        .unwrap_or(11000);

    let frappe_branch = value
        .get("apps")
        .and_then(toml::Value::as_array)
        .and_then(|apps| {
            apps.iter()
                .find(|entry| entry.get("name").and_then(toml::Value::as_str) == Some("frappe"))
                .or_else(|| apps.first())
                .and_then(|entry| entry.get("branch").and_then(toml::Value::as_str))
                .map(str::to_string)
        });

    let admin_table = value.get("admin").and_then(toml::Value::as_table);
    let admin_enabled = admin_table
        .and_then(|table| table.get("enabled"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);
    let admin_url = if admin_enabled {
        let domain = admin_table
            .and_then(|table| table.get("domain"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let tls = admin_table
            .and_then(|table| table.get("tls"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(false);
        let port = admin_table
            .and_then(|table| table.get("port"))
            .and_then(parse_toml_u16)
            .unwrap_or(8002);
        if let Some(domain) = domain {
            let scheme = if tls { "https" } else { "http" };
            Some(format!("{scheme}://{domain}"))
        } else {
            Some(format!("http://127.0.0.1:{port}"))
        }
    } else {
        None
    };

    Ok(PilotBenchToml {
        name,
        python,
        db_type,
        frappe_branch,
        ports: Some(PortBlock {
            webserver_port: http_port,
            socketio_port,
            redis_queue_port,
            redis_cache_port,
        }),
        admin_url,
    })
}

fn parse_toml_u16(value: &toml::Value) -> Option<u16> {
    value.as_integer().and_then(|n| u16::try_from(n).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pilot_bench_toml_ports_admin_and_branch() -> Result<()> {
        let raw = r#"
[bench]
name = "main"
python = "3.14"
http_port = 8010
socketio_port = 9010
db_type = "postgres"

[[apps]]
name = "frappe"
repo = "https://github.com/frappe/frappe"
branch = "version-16"

[redis]
cache_port = 13010
queue_port = 11010

[admin]
port = 8012
domain = ""
tls = false
"#;
        let parsed = parse_pilot_bench_toml(raw)?;
        assert_eq!(parsed.name.as_deref(), Some("main"));
        assert_eq!(parsed.python.as_deref(), Some("3.14"));
        assert_eq!(parsed.db_type.as_deref(), Some("postgres"));
        assert_eq!(parsed.frappe_branch.as_deref(), Some("version-16"));
        assert_eq!(parsed.admin_url.as_deref(), Some("http://127.0.0.1:8012"));
        assert_eq!(
            parsed.ports,
            Some(PortBlock {
                webserver_port: 8010,
                socketio_port: 9010,
                redis_queue_port: 11010,
                redis_cache_port: 13010,
            })
        );
        Ok(())
    }

    #[test]
    fn formats_https_admin_domain_and_respects_disabled_admin() -> Result<()> {
        let prod = r#"
[bench]
name = "prod"
[admin]
domain = "admin.example.com"
tls = true
"#;
        assert_eq!(
            parse_pilot_bench_toml(prod)?.admin_url.as_deref(),
            Some("https://admin.example.com")
        );

        let dev = r#"
[bench]
name = "dev-app"
[admin]
enabled = false
"#;
        assert_eq!(parse_pilot_bench_toml(dev)?.admin_url, None);
        Ok(())
    }
}
