use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use chrono::Utc;

use crate::pilot::locate_pilot;
use crate::runtime_resolver::which_binary;
use crate::types::{HealthItem, HealthItemStatus, HealthReport, HostEnvironment};

pub fn detect_host_environment() -> HostEnvironment {
    #[cfg(target_os = "macos")]
    {
        return HostEnvironment::MacOs;
    }
    #[cfg(target_os = "windows")]
    {
        return HostEnvironment::Windows;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(version) = fs::read_to_string("/proc/version") {
            let lower = version.to_ascii_lowercase();
            if lower.contains("microsoft") || lower.contains("wsl") {
                return HostEnvironment::Wsl2;
            }
        }
        HostEnvironment::Linux
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        HostEnvironment::Linux
    }
}

pub fn check_health() -> HealthReport {
    let environment = detect_host_environment();
    let pilot_install = locate_pilot();
    let has_pilot = pilot_install.is_some();
    let has_bench = which_binary("bench").is_some();

    let pilot_item = match pilot_install {
        Some(install) => {
            let version = read_tool_version(&install.executable, &["--version"]);
            HealthItem {
                id: "pilot".to_string(),
                label: "Frappe Pilot CLI".to_string(),
                required: true,
                status: HealthItemStatus::Ok,
                version,
                detail: Some(install.executable.display().to_string()),
                guidance: None,
            }
        }
        None => HealthItem {
            id: "pilot".to_string(),
            label: "Frappe Pilot CLI".to_string(),
            required: !has_bench,
            status: if has_bench {
                HealthItemStatus::Warning
            } else {
                HealthItemStatus::Missing
            },
            version: None,
            detail: Some("`pilot` not found on PATH or in ~/pilot/bin.".to_string()),
            guidance: Some(
                "Install Frappe Pilot with `curl -fsSL https://raw.githubusercontent.com/frappe/pilot/develop/install.sh | bash`."
                    .to_string(),
            ),
        },
    };

    let bench_item = check_cli_tool(
        "bench",
        "Legacy Bench CLI (fallback)",
        !has_pilot && has_bench,
        &["--version"],
        "Optional fallback for legacy benches: `uv tool install frappe-bench`.",
    );

    let items = vec![
        pilot_item,
        bench_item,
        check_redis_binary(),
        check_mariadb(environment),
        check_cli_tool(
            "uv",
            "uv (Python manager)",
            false,
            &["--version"],
            "Install uv (`curl -LsSf https://astral.sh/uv/install.sh | sh`) for per-bench Python versions.",
        ),
        check_cli_tool(
            "fnm",
            "fnm (Node manager)",
            false,
            &["--version"],
            "Install fnm (`curl -fsSL https://fnm.vercel.app/install | bash`) for per-bench Node versions.",
        ),
        check_cli_tool(
            "python3",
            "Python 3",
            true,
            &["--version"],
            "Install Python 3.12+ (or use `uv python install`).",
        ),
        check_cli_tool(
            "node",
            "Node.js",
            true,
            &["--version"],
            "Install Node.js 20+ (or use `fnm install 24`).",
        ),
        check_cli_tool(
            "git",
            "Git",
            true,
            &["--version"],
            "Install Git via your system package manager.",
        ),
    ];

    HealthReport {
        environment,
        checked_at: Utc::now().to_rfc3339(),
        items,
    }
}

fn check_cli_tool(
    binary: &str,
    label: &str,
    required: bool,
    version_args: &[&str],
    guidance: &str,
) -> HealthItem {
    let Some(path) = which_binary(binary) else {
        return HealthItem {
            id: binary.to_string(),
            label: label.to_string(),
            required,
            status: if required {
                HealthItemStatus::Missing
            } else {
                HealthItemStatus::Warning
            },
            version: None,
            detail: Some(format!("`{binary}` not found on PATH.")),
            guidance: Some(guidance.to_string()),
        };
    };

    let version = read_tool_version(&path, version_args);
    HealthItem {
        id: binary.to_string(),
        label: label.to_string(),
        required,
        status: HealthItemStatus::Ok,
        version,
        detail: Some(path.display().to_string()),
        guidance: None,
    }
}

fn check_redis_binary() -> HealthItem {
    // Each bench starts its own isolated redis-server instances on per-bench ports
    // (11000+N / 13000+N), so we only verify the redis-server binary is installed.
    check_cli_tool(
        "redis-server",
        "Redis Server (binary)",
        true,
        &["--version"],
        "Install `redis-server` (`sudo apt install redis-server` or `brew install redis`).",
    )
}

fn check_mariadb(environment: HostEnvironment) -> HealthItem {
    let tcp_addr: SocketAddr = ([127, 0, 0, 1], 3306).into();
    let tcp_reachable = TcpStream::connect_timeout(&tcp_addr, Duration::from_millis(400)).is_ok();
    let socket_paths = [
        Path::new("/run/mysqld/mysqld.sock"),
        Path::new("/var/run/mysqld/mysqld.sock"),
        Path::new("/tmp/mysql.sock"),
    ];
    let socket_present = socket_paths.iter().any(|path| path.exists());

    if tcp_reachable || socket_present {
        let detail = if tcp_reachable {
            "Reachable on 127.0.0.1:3306".to_string()
        } else {
            "Unix socket detected".to_string()
        };
        let version = which_binary("mariadb")
            .or_else(|| which_binary("mysql"))
            .and_then(|binary| read_tool_version(&binary, &["--version"]));
        return HealthItem {
            id: "mariadb".to_string(),
            label: "MariaDB".to_string(),
            required: true,
            status: HealthItemStatus::Ok,
            version,
            detail: Some(detail),
            guidance: None,
        };
    }

    let has_mariadb_binary = which_binary("mariadbd").is_some()
        || which_binary("mysqld").is_some()
        || which_binary("mariadb").is_some()
        || Path::new("/usr/sbin/mariadbd").is_file()
        || Path::new("/usr/sbin/mysqld").is_file();

    if has_mariadb_binary {
        let guidance = match environment {
            HostEnvironment::MacOs => "Start MariaDB with `brew services start mariadb`.",
            HostEnvironment::Linux | HostEnvironment::Wsl2 => {
                "Start MariaDB with `sudo systemctl start mariadb || sudo service mariadb start`."
            }
            HostEnvironment::Windows => "Start MariaDB inside your WSL2 distribution.",
        };

        return HealthItem {
            id: "mariadb".to_string(),
            label: "MariaDB".to_string(),
            required: true,
            status: HealthItemStatus::Offline,
            version: None,
            detail: Some(
                "Installed, but not reachable on 127.0.0.1:3306 or standard Unix socket."
                    .to_string(),
            ),
            guidance: Some(guidance.to_string()),
        };
    }

    let guidance = match environment {
        HostEnvironment::MacOs => {
            "Install MariaDB with `brew install mariadb && brew services start mariadb`."
        }
        HostEnvironment::Linux | HostEnvironment::Wsl2 => {
            "Install MariaDB with `sudo apt-get install -y mariadb-server libmariadb-dev` (or your distro's package manager)."
        }
        HostEnvironment::Windows => "Install MariaDB inside your WSL2 distribution.",
    };

    HealthItem {
        id: "mariadb".to_string(),
        label: "MariaDB".to_string(),
        required: true,
        status: HealthItemStatus::Missing,
        version: None,
        detail: Some("MariaDB server is not installed.".to_string()),
        guidance: Some(guidance.to_string()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageManager {
    Apt,
    Dnf,
    Pacman,
    Brew,
    Unknown,
}

impl PackageManager {
    pub fn label(self) -> &'static str {
        match self {
            PackageManager::Apt => "apt",
            PackageManager::Dnf => "dnf",
            PackageManager::Pacman => "pacman",
            PackageManager::Brew => "Homebrew",
            PackageManager::Unknown => "manual",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DependencyInstallPlan {
    pub item_id: String,
    pub action_label: String,
    pub summary: String,
    pub command: String,
    pub requires_sudo: bool,
}

pub fn detect_package_manager(environment: HostEnvironment) -> PackageManager {
    if environment == HostEnvironment::MacOs {
        if which_binary("brew").is_some() {
            return PackageManager::Brew;
        }
        return PackageManager::Unknown;
    }
    if which_binary("apt-get").is_some() {
        PackageManager::Apt
    } else if which_binary("dnf").is_some() {
        PackageManager::Dnf
    } else if which_binary("pacman").is_some() {
        PackageManager::Pacman
    } else if which_binary("brew").is_some() {
        PackageManager::Brew
    } else {
        PackageManager::Unknown
    }
}

pub fn install_plan_for_item(
    item_id: &str,
    status: HealthItemStatus,
    environment: HostEnvironment,
    package_manager: PackageManager,
) -> Option<DependencyInstallPlan> {
    if status == HealthItemStatus::Ok {
        return None;
    }

    match item_id {
        "pilot" => Some(DependencyInstallPlan {
            item_id: "pilot".to_string(),
            action_label: "Install Pilot".to_string(),
            summary: "Install Frappe Pilot CLI into ~/pilot".to_string(),
            command: "curl -fsSL https://raw.githubusercontent.com/frappe/pilot/develop/install.sh | bash".to_string(),
            requires_sudo: false,
        }),
        "bench" => Some(DependencyInstallPlan {
            item_id: "bench".to_string(),
            action_label: "Install Bench".to_string(),
            summary: "Install legacy frappe-bench CLI via uv or pipx".to_string(),
            command: "if command -v uv >/dev/null 2>&1; then uv tool install frappe-bench; elif command -v pipx >/dev/null 2>&1; then pipx install frappe-bench; else python3 -m pip install --user frappe-bench; fi".to_string(),
            requires_sudo: false,
        }),
        "redis-server" => {
            let (command, requires_sudo) = match package_manager {
                PackageManager::Apt => (
                    if environment == HostEnvironment::Wsl2 {
                        "sudo apt-get update && sudo apt-get install -y redis-server && (sudo service redis-server start || true)"
                    } else {
                        "sudo apt-get update && sudo apt-get install -y redis-server && (sudo systemctl enable --now redis-server || sudo service redis-server start || true)"
                    },
                    true,
                ),
                PackageManager::Dnf => (
                    "sudo dnf install -y redis && sudo systemctl enable --now redis",
                    true,
                ),
                PackageManager::Pacman => (
                    "sudo pacman -Sy --noconfirm redis && sudo systemctl enable --now redis",
                    true,
                ),
                PackageManager::Brew => ("brew install redis && brew services start redis", false),
                PackageManager::Unknown => return None,
            };
            Some(DependencyInstallPlan {
                item_id: "redis-server".to_string(),
                action_label: "Install Redis".to_string(),
                summary: format!("Install Redis Server via {}", package_manager.label()),
                command: command.to_string(),
                requires_sudo,
            })
        }
        "mariadb" => {
            if status == HealthItemStatus::Offline {
                let (command, requires_sudo) = match environment {
                    HostEnvironment::MacOs => ("brew services start mariadb", false),
                    HostEnvironment::Wsl2 => (
                        "sudo service mariadb start || sudo systemctl start mariadb",
                        true,
                    ),
                    _ => (
                        "sudo systemctl start mariadb || sudo service mariadb start",
                        true,
                    ),
                };
                return Some(DependencyInstallPlan {
                    item_id: "mariadb".to_string(),
                    action_label: "Start MariaDB".to_string(),
                    summary: "Start the local MariaDB service".to_string(),
                    command: command.to_string(),
                    requires_sudo,
                });
            }

            let (command, requires_sudo) = match package_manager {
                PackageManager::Apt => (
                    if environment == HostEnvironment::Wsl2 {
                        "sudo apt-get update && sudo apt-get install -y mariadb-server mariadb-client libmariadb-dev && sudo service mariadb start"
                    } else {
                        "sudo apt-get update && sudo apt-get install -y mariadb-server mariadb-client libmariadb-dev && (sudo systemctl enable --now mariadb || sudo service mariadb start)"
                    },
                    true,
                ),
                PackageManager::Dnf => (
                    "sudo dnf install -y mariadb-server mariadb mariadb-connector-c-devel && sudo systemctl enable --now mariadb",
                    true,
                ),
                PackageManager::Pacman => (
                    "sudo pacman -Sy --noconfirm mariadb && sudo mariadb-install-db --user=mysql --basedir=/usr --datadir=/var/lib/mysql && sudo systemctl enable --now mariadb",
                    true,
                ),
                PackageManager::Brew => {
                    ("brew install mariadb && brew services start mariadb", false)
                }
                PackageManager::Unknown => return None,
            };
            Some(DependencyInstallPlan {
                item_id: "mariadb".to_string(),
                action_label: "Install MariaDB".to_string(),
                summary: format!("Install & start MariaDB via {}", package_manager.label()),
                command: command.to_string(),
                requires_sudo,
            })
        }
        "uv" => Some(DependencyInstallPlan {
            item_id: "uv".to_string(),
            action_label: "Install uv".to_string(),
            summary: "Install uv Python package & version manager".to_string(),
            command: "curl -LsSf https://astral.sh/uv/install.sh | sh".to_string(),
            requires_sudo: false,
        }),
        "fnm" => Some(DependencyInstallPlan {
            item_id: "fnm".to_string(),
            action_label: "Install fnm".to_string(),
            summary: "Install fnm Node.js version manager".to_string(),
            command: "curl -fsSL https://fnm.vercel.app/install | bash".to_string(),
            requires_sudo: false,
        }),
        "python3" => {
            let (command, requires_sudo) = match package_manager {
                PackageManager::Apt => (
                    "sudo apt-get update && sudo apt-get install -y python3 python3-dev python3-venv python3-pip",
                    true,
                ),
                PackageManager::Dnf => (
                    "sudo dnf install -y python3 python3-devel python3-pip",
                    true,
                ),
                PackageManager::Pacman => ("sudo pacman -Sy --noconfirm python python-pip", true),
                PackageManager::Brew => ("brew install python", false),
                PackageManager::Unknown => return None,
            };
            Some(DependencyInstallPlan {
                item_id: "python3".to_string(),
                action_label: "Install Python 3".to_string(),
                summary: format!("Install Python 3 via {}", package_manager.label()),
                command: command.to_string(),
                requires_sudo,
            })
        }
        "node" => {
            let (command, requires_sudo) = if which_binary("fnm").is_some() {
                ("fnm install 24 && fnm default 24", false)
            } else {
                match package_manager {
                    PackageManager::Apt => (
                        "sudo apt-get update && sudo apt-get install -y nodejs npm",
                        true,
                    ),
                    PackageManager::Dnf => ("sudo dnf install -y nodejs npm", true),
                    PackageManager::Pacman => ("sudo pacman -Sy --noconfirm nodejs npm", true),
                    PackageManager::Brew => ("brew install node", false),
                    PackageManager::Unknown => {
                        ("curl -fsSL https://fnm.vercel.app/install | bash", false)
                    }
                }
            };
            Some(DependencyInstallPlan {
                item_id: "node".to_string(),
                action_label: "Install Node.js".to_string(),
                summary: "Install Node.js runtime".to_string(),
                command: command.to_string(),
                requires_sudo,
            })
        }
        "git" => {
            let (command, requires_sudo) = match package_manager {
                PackageManager::Apt => ("sudo apt-get update && sudo apt-get install -y git", true),
                PackageManager::Dnf => ("sudo dnf install -y git", true),
                PackageManager::Pacman => ("sudo pacman -Sy --noconfirm git", true),
                PackageManager::Brew => ("brew install git", false),
                PackageManager::Unknown => return None,
            };
            Some(DependencyInstallPlan {
                item_id: "git".to_string(),
                action_label: "Install Git".to_string(),
                summary: format!("Install Git via {}", package_manager.label()),
                command: command.to_string(),
                requires_sudo,
            })
        }
        "gh" => {
            let (command, requires_sudo) = match package_manager {
                PackageManager::Apt => ("sudo apt-get update && sudo apt-get install -y gh", true),
                PackageManager::Dnf => ("sudo dnf install -y gh", true),
                PackageManager::Pacman => ("sudo pacman -Sy --noconfirm github-cli", true),
                PackageManager::Brew => ("brew install gh", false),
                PackageManager::Unknown => return None,
            };
            Some(DependencyInstallPlan {
                item_id: "gh".to_string(),
                action_label: "Install GitHub CLI".to_string(),
                summary: format!("Install GitHub CLI (`gh`) via {}", package_manager.label()),
                command: command.to_string(),
                requires_sudo,
            })
        }
        _ => None,
    }
}

pub fn install_all_missing_plan(
    report: &HealthReport,
    package_manager: PackageManager,
) -> Option<DependencyInstallPlan> {
    let mut steps: Vec<String> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    let mut requires_sudo = false;

    // Install system/base packages first, then uv/fnm, then Frappe Pilot last.
    let ordered_ids = [
        "git",
        "python3",
        "node",
        "redis-server",
        "mariadb",
        "uv",
        "fnm",
        "pilot",
    ];

    for target_id in ordered_ids {
        let Some(item) = report.items.iter().find(|entry| entry.id == target_id) else {
            continue;
        };
        if item.status == HealthItemStatus::Ok {
            continue;
        }
        let Some(plan) =
            install_plan_for_item(&item.id, item.status, report.environment, package_manager)
        else {
            continue;
        };
        requires_sudo |= plan.requires_sudo;
        labels.push(item.label.clone());
        steps.push(format!("echo '==> {}' && ({})", plan.summary, plan.command));
    }

    if steps.is_empty() {
        return None;
    }

    Some(DependencyInstallPlan {
        item_id: "all".to_string(),
        action_label: format!("Install All Missing ({})", steps.len()),
        summary: format!("Install/start: {}", labels.join(", ")),
        command: format!(
            "set -e\n{}\necho '==> Done! Click Re-check in Benchpress Onboarding.'",
            steps.join("\n")
        ),
        requires_sudo,
    })
}

fn read_tool_version(binary: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new(binary).args(args).output().ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let first_line = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(first_line.chars().take(80).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_report_includes_expected_core_checks() {
        let report = check_health();
        let ids: Vec<&str> = report.items.iter().map(|item| item.id.as_str()).collect();
        assert!(ids.contains(&"pilot"));
        assert!(ids.contains(&"bench"));
        assert!(ids.contains(&"redis-server"));
        assert!(ids.contains(&"mariadb"));
        assert!(ids.contains(&"python3"));
        assert!(ids.contains(&"node"));
        assert!(ids.contains(&"git"));
        assert!(!report.checked_at.is_empty());
    }

    #[test]
    fn builds_dependency_install_plans_across_package_managers() {
        let pilot = install_plan_for_item(
            "pilot",
            HealthItemStatus::Missing,
            HostEnvironment::Linux,
            PackageManager::Apt,
        )
        .expect("pilot plan");
        assert!(pilot.command.contains("frappe/pilot"));
        assert!(!pilot.requires_sudo);

        let mariadb_missing = install_plan_for_item(
            "mariadb",
            HealthItemStatus::Missing,
            HostEnvironment::Linux,
            PackageManager::Apt,
        )
        .expect("mariadb missing plan");
        assert_eq!(mariadb_missing.action_label, "Install MariaDB");
        assert!(mariadb_missing.command.contains("mariadb-server"));

        let mariadb_offline = install_plan_for_item(
            "mariadb",
            HealthItemStatus::Offline,
            HostEnvironment::Linux,
            PackageManager::Apt,
        )
        .expect("mariadb offline plan");
        assert_eq!(mariadb_offline.action_label, "Start MariaDB");
        assert!(mariadb_offline.command.contains("start mariadb"));

        let redis_brew = install_plan_for_item(
            "redis-server",
            HealthItemStatus::Missing,
            HostEnvironment::MacOs,
            PackageManager::Brew,
        )
        .expect("redis brew plan");
        assert!(redis_brew.command.contains("brew install redis"));
        assert!(!redis_brew.requires_sudo);

        let report = HealthReport {
            environment: HostEnvironment::Linux,
            checked_at: "2026-12-31T00:00:00Z".to_string(),
            items: vec![
                HealthItem {
                    id: "pilot".into(),
                    label: "Frappe Pilot CLI".into(),
                    required: true,
                    status: HealthItemStatus::Missing,
                    version: None,
                    detail: None,
                    guidance: None,
                },
                HealthItem {
                    id: "redis-server".into(),
                    label: "Redis Server".into(),
                    required: true,
                    status: HealthItemStatus::Missing,
                    version: None,
                    detail: None,
                    guidance: None,
                },
                HealthItem {
                    id: "mariadb".into(),
                    label: "MariaDB".into(),
                    required: true,
                    status: HealthItemStatus::Offline,
                    version: None,
                    detail: None,
                    guidance: None,
                },
            ],
        };
        let combined =
            install_all_missing_plan(&report, PackageManager::Apt).expect("combined install plan");
        assert_eq!(combined.action_label, "Install All Missing (3)");
        assert!(combined.command.contains("redis-server"));
        assert!(combined.command.contains("start mariadb"));
        assert!(combined.command.contains("frappe/pilot"));
        assert!(combined.requires_sudo);
    }
}
