use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BenchStatus {
    Stopped,
    Running,
    Debug,
    RunningOtherWindow,
    DebugOtherWindow,
    Degraded,
}

impl BenchStatus {
    pub fn is_running(self) -> bool {
        matches!(
            self,
            Self::Running | Self::Debug | Self::RunningOtherWindow | Self::DebugOtherWindow
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Stopped => "Stopped",
            Self::Running => "Running",
            Self::Debug => "Debug Mode",
            Self::RunningOtherWindow => "Running (other window)",
            Self::DebugOtherWindow => "Debug Mode (other window)",
            Self::Degraded => "Degraded",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchRunMode {
    Normal,
    Debug,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchManager {
    Pilot,
    #[default]
    Bench,
}

impl BenchManager {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pilot => "Pilot",
            Self::Bench => "Bench",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BenchSource {
    Workspace,
    Pilot,
    ScanRoot,
    Manual,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MariadbAuthMode {
    #[default]
    Password,
    Socket,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortBlock {
    pub webserver_port: u16,
    pub socketio_port: u16,
    pub redis_queue_port: u16,
    pub redis_cache_port: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SiteAppsStatus {
    #[default]
    Idle,
    Loading,
    Ok,
    DbOffline,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteInfo {
    pub name: String,
    pub path: PathBuf,
    pub developer_mode: bool,
    pub installed_apps: Option<Vec<String>>,
    pub apps_status: SiteAppsStatus,
    pub apps_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInfo {
    pub name: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub version: Option<String>,
    pub is_in_apps_txt: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchInfo {
    pub name: String,
    pub path: PathBuf,
    pub realpath: PathBuf,
    #[serde(default)]
    pub manager: BenchManager,
    pub source: BenchSource,
    pub status: BenchStatus,
    pub diagnostic: Option<String>,
    pub frappe_branch: Option<String>,
    pub frappe_version: Option<String>,
    pub python_path: Option<PathBuf>,
    pub node_path: Option<PathBuf>,
    pub node_version_override: Option<String>,
    pub ports: Option<PortBlock>,
    pub admin_url: Option<String>,
    pub db_type: Option<String>,
    pub dns_multitenant: bool,
    pub is_slow_wsl_mount: bool,
    pub apps: Vec<AppInfo>,
    pub sites: Vec<SiteInfo>,
    pub procfile_processes: Vec<String>,
    pub port_conflicts: Vec<String>,
    pub owner_window_id: Option<String>,
    pub pgid: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningBenchRecord {
    pub bench_path: PathBuf,
    pub pgid: u32,
    pub mode: BenchRunMode,
    pub owner_window_id: String,
    pub started_at: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthItemStatus {
    Ok,
    Missing,
    Warning,
    Offline,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthItem {
    pub id: String,
    pub label: String,
    pub required: bool,
    pub status: HealthItemStatus,
    pub version: Option<String>,
    pub detail: Option<String>,
    pub guidance: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostEnvironment {
    Linux,
    Wsl2,
    MacOs,
    Windows,
}

impl HostEnvironment {
    pub fn label(self) -> &'static str {
        match self {
            Self::Linux => "Native Linux",
            Self::Wsl2 => "WSL2",
            Self::MacOs => "macOS",
            Self::Windows => "Windows",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthReport {
    pub environment: HostEnvironment,
    pub checked_at: String,
    pub items: Vec<HealthItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeRuntimeSource {
    Override,
    Procfile,
    System,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRuntimeSelection {
    pub node_path: Option<PathBuf>,
    pub node_bin_dir: Option<PathBuf>,
    pub version: Option<String>,
    pub source: NodeRuntimeSource,
    pub warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateBenchInput {
    #[serde(default)]
    pub manager: BenchManager,
    pub name: String,
    pub parent_dir: PathBuf,
    pub branch: String,
    pub database: Option<String>,
    pub python_version: Option<String>,
    pub node_version: Option<String>,
    pub skip_assets: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSiteInput {
    pub site_name: String,
    pub admin_password: String,
    pub install_apps: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateAppInput {
    pub app_name: String,
    pub app_title: String,
    pub app_description: String,
    pub app_publisher: String,
    pub app_email: String,
    pub app_license: String,
    pub create_git_repo: bool,
    pub create_github_workflow: bool,
    pub target_site: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetAppInput {
    pub source: String,
    pub branch: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSiteInput {
    pub site_name: String,
    pub with_files: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreSiteInput {
    pub site_name: String,
    pub db_backup_path: PathBuf,
    pub public_files_path: Option<PathBuf>,
    pub private_files_path: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DropSiteInput {
    pub site_name: String,
    pub backup_before_drop: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppPreset {
    pub name: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub repo_url: &'static str,
}

pub const APP_PRESETS: &[AppPreset] = &[
    AppPreset {
        name: "erpnext",
        label: "ERPNext",
        description: "Open-source ERP covering accounting, inventory, HR, and manufacturing.",
        repo_url: "https://github.com/frappe/erpnext",
    },
    AppPreset {
        name: "hrms",
        label: "Frappe HR",
        description: "Human resources, payroll, leave, and attendance management.",
        repo_url: "https://github.com/frappe/hrms",
    },
    AppPreset {
        name: "payments",
        label: "Payments",
        description: "Payment gateway integrations for Frappe and ERPNext.",
        repo_url: "https://github.com/frappe/payments",
    },
    AppPreset {
        name: "wiki",
        label: "Wiki",
        description: "Documentation and knowledge base builder.",
        repo_url: "https://github.com/frappe/wiki",
    },
    AppPreset {
        name: "insights",
        label: "Insights",
        description: "SQL analytics and dashboards.",
        repo_url: "https://github.com/frappe/insights",
    },
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DbAuthCredentials {
    pub mode: MariadbAuthMode,
    pub root_password: Option<String>,
    pub root_username: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReassignPortsResult {
    pub backups: Vec<PathBuf>,
    pub block: PortBlock,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum SiteAppsResult {
    Ok { apps: Vec<String> },
    DbOffline { message: String },
}
