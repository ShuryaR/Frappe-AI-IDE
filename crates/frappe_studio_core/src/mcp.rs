//! Built-in JSON-RPC 2.0 stdio MCP server exposing full Frappe Studio tooling
//! (benches, sites, apps, DocTypes, logs, lifecycle, config, debugger, and Frappe CLI)
//! to ACP/AI agents.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};

use crate::app_scaffolder::{
    create_app, get_app, install_app_on_site, remove_app, uninstall_app_from_site,
};
use crate::bench_discovery::{DiscoverBenchesOptions, discover_benches, inspect_bench};
use crate::bench_runner::{
    build_bench_assets, create_bench, init_pilot_bench, list_site_apps, run_bench_command,
    run_frappe_cli_command, spawn_bench_process, stop_bench_process,
};
use crate::debugger_config::generate_zed_debug_config;
use crate::health_checker::check_health;
use crate::oobe_credentials::{default_oobe_credentials_path, read_oobe_credentials};
use crate::port_allocator::{
    allocate_free_port_block, apply_port_block_to_bench, default_is_port_free,
    detect_port_conflicts,
};
use crate::process_registry::{BenchLock, ProcessRegistry, bench_log_path, default_data_dir};
use crate::runtime_resolver::resolve_existing_bench_node;
use crate::site_manager::{
    backup_site, check_hosts_warning, clear_site_cache, create_site, drop_site, migrate_site,
    restore_site, site_browser_url, validate_site_name,
};
use crate::types::{
    APP_PRESETS, BackupSiteInput, BenchInfo, BenchManager, BenchRunMode, BenchSource,
    CreateAppInput, CreateBenchInput, CreateSiteInput, DbAuthCredentials, DropSiteInput,
    GetAppInput, MariadbAuthMode, RestoreSiteInput, RunningBenchRecord, SiteAppsResult,
};

const PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "frappe-studio-mcp";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_MCP_OUTPUT_LINES: usize = 400;
const STOP_GRACE_TIMEOUT: Duration = Duration::from_secs(5);
const DB_CREDENTIALS_URL: &str = "https://frappe-studio.local/mariadb-root";

#[derive(Clone, Debug)]
pub struct McpServerConfig {
    pub default_scan_roots: Vec<PathBuf>,
    pub default_manual_benches: Vec<PathBuf>,
    pub data_dir: PathBuf,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            default_scan_roots: vec![PathBuf::from("~/frappe-benches")],
            default_manual_benches: Vec::new(),
            data_dir: default_data_dir(),
        }
    }
}

struct OutputBuffer {
    lines: Vec<String>,
    total_lines: usize,
    truncated: bool,
}

impl OutputBuffer {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            total_lines: 0,
            truncated: false,
        }
    }

    fn push(&mut self, line: &str) {
        self.total_lines += 1;
        if self.lines.len() >= MAX_MCP_OUTPUT_LINES {
            self.lines.remove(0);
            self.truncated = true;
        }
        self.lines.push(line.to_string());
    }

    fn to_json(&self) -> Value {
        json!({
            "total_lines": self.total_lines,
            "truncated": self.truncated,
            "output_lines": self.lines,
        })
    }
}

pub fn run_stdio_server(
    reader: impl BufRead,
    mut writer: impl Write,
    config: &McpServerConfig,
) -> Result<()> {
    for line_result in reader.lines() {
        let line = line_result?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(request) => handle_jsonrpc_message(&request, config),
            Err(error) => Some(jsonrpc_error(
                Value::Null,
                -32700,
                &format!("Parse error: {error}"),
            )),
        };
        if let Some(payload) = response {
            writeln!(writer, "{}", serde_json::to_string(&payload)?)?;
            writer.flush()?;
        }
    }
    Ok(())
}

pub fn handle_jsonrpc_message(request: &Value, config: &McpServerConfig) -> Option<Value> {
    let method = request.get("method").and_then(Value::as_str)?;
    let id = request.get("id").cloned();

    if method.starts_with("notifications/") || id.is_none() {
        return None;
    }
    let id = id.unwrap_or(Value::Null);
    let params = request.get("params").cloned().unwrap_or(Value::Null);

    let response = match method {
        "initialize" => jsonrpc_result(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": SERVER_VERSION
                }
            }),
        ),
        "ping" => jsonrpc_result(id, json!({})),
        "tools/list" => jsonrpc_result(id, json!({ "tools": tool_definitions() })),
        "tools/call" => handle_tool_call(id, &params, config),
        other => jsonrpc_error(id, -32601, &format!("Method not found: {other}")),
    };

    Some(response)
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "frappe_studio_list_benches",
            "description": "Discover local Frappe Pilot and legacy benches, their running/debug status, ports, sites, apps, and port conflicts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scan_roots": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional parent directories to scan for legacy benches."
                    },
                    "workspace_folders": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional workspace paths to search upward for an enclosing bench."
                    },
                    "manual_benches": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional explicit bench directories."
                    }
                }
            }
        },
        {
            "name": "frappe_studio_health",
            "description": "Check local Frappe development prerequisites (pilot, bench fallback, redis-server, MariaDB, uv, fnm, python3, node, git) and host OS/WSL2 environment.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "frappe_studio_get_site_apps",
            "description": "List apps currently installed on a Frappe site using `pilot -b <bench> list-site-apps <site>` (Pilot) or `bench --site <site> list-apps` (legacy bench).",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path", "site_name"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "site_name": { "type": "string" }
                }
            }
        },
        {
            "name": "frappe_studio_find_doctypes",
            "description": "Search DocType JSON definitions across apps in a Frappe bench without requiring a running database.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "app_name": { "type": "string", "description": "Optional app name filter." },
                    "query": { "type": "string", "description": "Optional case-insensitive substring filter on DocType name or module." },
                    "limit": { "type": "integer", "description": "Maximum results to return (default 50, max 500)." }
                }
            }
        },
        {
            "name": "frappe_studio_doctype_info",
            "description": "Read a DocType JSON schema (fields, permissions, flags, and .py/.js controller paths) from a Frappe bench.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path", "doctype"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "doctype": { "type": "string", "description": "DocType name (for example 'Sales Invoice' or 'sales_invoice')." },
                    "app_name": { "type": "string", "description": "Optional app name to disambiguate." }
                }
            }
        },
        {
            "name": "frappe_studio_read_logs",
            "description": "Read the trailing lines of a bench's runtime log file (or a specific file under Pilot's logs/ directory).",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "lines": { "type": "integer", "description": "Number of trailing lines to return (default 100, max 1000)." },
                    "log_file": { "type": "string", "description": "Optional log filename inside `<bench>/logs/` (defaults to the managed bench runtime log)." }
                }
            }
        },
        {
            "name": "frappe_studio_create_bench",
            "description": "Create and initialize a new Frappe bench using Frappe Pilot (default/recommended) or legacy `bench init` with isolated ports.",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string", "description": "Bench folder/name (e.g. 'my-bench')." },
                    "manager": {
                        "type": "string",
                        "enum": ["pilot", "bench"],
                        "description": "Bench manager to use (default: 'pilot')."
                    },
                    "branch": { "type": "string", "description": "Frappe git branch (default: 'version-16')." },
                    "database": {
                        "type": "string",
                        "enum": ["mariadb", "postgres", "sqlite"],
                        "description": "Database engine for Pilot benches (default: 'mariadb')."
                    },
                    "parent_dir": { "type": "string", "description": "Parent directory for legacy `bench` creation (default: '~/frappe-benches')." },
                    "python_version": { "type": "string", "description": "Optional Python version for legacy bench." },
                    "node_version": { "type": "string", "description": "Optional Node.js version for legacy bench." },
                    "skip_assets": { "type": "boolean", "description": "Skip frontend/asset build during init (default: false)." }
                }
            }
        },
        {
            "name": "frappe_studio_start_bench",
            "description": "Start a Frappe bench in normal mode (Pilot or legacy bench) or Debug Mode (legacy bench without web process for Debugpy).",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "mode": {
                        "type": "string",
                        "enum": ["normal", "debug"],
                        "description": "Run mode (default: 'normal')."
                    },
                    "node_version": { "type": "string", "description": "Optional fnm Node version override." }
                }
            }
        },
        {
            "name": "frappe_studio_stop_bench",
            "description": "Stop a running Frappe Pilot or legacy bench cleanly.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path"],
                "properties": {
                    "bench_path": { "type": "string" }
                }
            }
        },
        {
            "name": "frappe_studio_build_assets",
            "description": "Build frontend JS/CSS assets for a bench (`pilot build` or `bench build`).",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "node_version": { "type": "string", "description": "Optional fnm Node version override." }
                }
            }
        },
        {
            "name": "frappe_studio_reassign_ports",
            "description": "Allocate and apply a conflict-free 4-port block (webserver, socketio, redis_queue, redis_cache) to a stopped legacy bench.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "scan_roots": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional additional scan roots to check for port collisions."
                    }
                }
            }
        },
        {
            "name": "frappe_studio_setup_debugger",
            "description": "Generate or update a Benchpress/Zed `.zed/debug.json` Debugpy configuration for a Frappe bench.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "target_dir": { "type": "string", "description": "Directory where `.zed/debug.json` should be written (defaults to bench_path)." }
                }
            }
        },
        {
            "name": "frappe_studio_create_site",
            "description": "Create a new Frappe site in a Pilot or legacy bench, install optional apps, and enable `developer_mode=1`.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path", "site_name"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "site_name": { "type": "string", "description": "Site hostname, preferably `*.localhost` (e.g. 'demo.localhost')." },
                    "admin_password": { "type": "string", "description": "Administrator password (default: 'admin')." },
                    "install_apps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional bench apps to install on the new site."
                    },
                    "mariadb_auth_mode": { "type": "string", "enum": ["password", "socket"] },
                    "mariadb_root_username": { "type": "string" },
                    "mariadb_root_password": { "type": "string" }
                }
            }
        },
        {
            "name": "frappe_studio_migrate_site",
            "description": "Run Frappe database migrations on a specific site or on `'all'` sites in a bench.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "site_name": { "type": "string", "description": "Site name or 'all' (default: 'all')." }
                }
            }
        },
        {
            "name": "frappe_studio_clear_cache",
            "description": "Clear Frappe Redis/site cache for a specific site or `'all'` sites in a bench.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "site_name": { "type": "string", "description": "Site name or 'all' (default: 'all')." }
                }
            }
        },
        {
            "name": "frappe_studio_backup_site",
            "description": "Create a database backup (and optionally public/private files archives) for a Frappe site.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path", "site_name"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "site_name": { "type": "string" },
                    "with_files": { "type": "boolean", "description": "Include public and private files tarballs (default: true)." }
                }
            }
        },
        {
            "name": "frappe_studio_restore_site",
            "description": "Restore a Frappe site from a `.sql` / `.sql.gz` database backup and optional public/private files archives.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path", "site_name", "db_backup_path"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "site_name": { "type": "string" },
                    "db_backup_path": { "type": "string" },
                    "public_files_path": { "type": "string" },
                    "private_files_path": { "type": "string" },
                    "mariadb_auth_mode": { "type": "string", "enum": ["password", "socket"] },
                    "mariadb_root_username": { "type": "string" },
                    "mariadb_root_password": { "type": "string" }
                }
            }
        },
        {
            "name": "frappe_studio_drop_site",
            "description": "Permanently drop a Frappe site and its database. Requires `confirm_site_name` to match `site_name`.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path", "site_name", "confirm_site_name"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "site_name": { "type": "string" },
                    "confirm_site_name": { "type": "string", "description": "Must match `site_name` exactly to confirm permanent deletion." },
                    "backup_before_drop": { "type": "boolean", "description": "Take a backup before dropping (default: true)." },
                    "mariadb_auth_mode": { "type": "string", "enum": ["password", "socket"] },
                    "mariadb_root_username": { "type": "string" },
                    "mariadb_root_password": { "type": "string" }
                }
            }
        },
        {
            "name": "frappe_studio_set_site_config",
            "description": "Set a key/value pair in a site's `site_config.json` (for example `developer_mode` = `1`).",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path", "site_name", "key", "value"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "site_name": { "type": "string" },
                    "key": { "type": "string" },
                    "value": { "type": "string", "description": "Value to set (passed to Frappe `set-config`)." },
                    "parse": { "type": "boolean", "description": "Parse value as JSON/int/bool (default: true)." }
                }
            }
        },
        {
            "name": "frappe_studio_create_app",
            "description": "Scaffold a new custom Frappe app in a bench (with optional Git init, CI workflow, and immediate installation onto a site).",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path", "app_name"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "app_name": { "type": "string", "description": "Lowercase snake_case app name (e.g. 'my_custom_app')." },
                    "app_title": { "type": "string" },
                    "app_description": { "type": "string" },
                    "app_publisher": { "type": "string" },
                    "app_email": { "type": "string" },
                    "app_license": { "type": "string", "description": "License identifier (default: 'MIT')." },
                    "create_git_repo": { "type": "boolean", "description": "Initialize a git repo on legacy benches (default: true)." },
                    "create_github_workflow": { "type": "boolean", "description": "Include GitHub Actions CI workflow (default: false)." },
                    "target_site": { "type": "string", "description": "Optional site name to immediately install the new app onto." }
                }
            }
        },
        {
            "name": "frappe_studio_get_app",
            "description": "Download and install an existing Frappe app from a Git URL or preset name (e.g. 'erpnext', 'hrms', 'crm', 'helpdesk', 'insights', 'lms', 'payments', 'wiki').",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path", "source"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "source": { "type": "string", "description": "Git repository URL or Frappe preset app name." },
                    "branch": { "type": "string", "description": "Optional git branch (e.g. 'version-16')." }
                }
            }
        },
        {
            "name": "frappe_studio_install_app",
            "description": "Install an app that already exists in a bench onto a specific site.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path", "site_name", "app_name"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "site_name": { "type": "string" },
                    "app_name": { "type": "string" }
                }
            }
        },
        {
            "name": "frappe_studio_uninstall_app",
            "description": "Uninstall an app from a specific site while keeping the app folder in the bench.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path", "site_name", "app_name"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "site_name": { "type": "string" },
                    "app_name": { "type": "string" }
                }
            }
        },
        {
            "name": "frappe_studio_remove_app",
            "description": "Remove an app from a bench. Refuses if the app is `frappe` or still installed on any site in the bench.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path", "app_name"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "app_name": { "type": "string" }
                }
            }
        },
        {
            "name": "frappe_studio_run_frappe_command",
            "description": "Run a non-interactive Frappe CLI command (`pilot -b <name> frappe <args...>` for Pilot or `bench <args...>` for legacy bench), such as `run-tests`, `execute`, `export-fixtures`, `show-config`, or `list-apps`.",
            "inputSchema": {
                "type": "object",
                "required": ["bench_path", "args"],
                "properties": {
                    "bench_path": { "type": "string" },
                    "site_name": { "type": "string", "description": "Optional site name; prepends `--site <site_name>` if not already present in `args`." },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "CLI arguments to pass to Frappe (for example `[\"run-tests\", \"--app\", \"my_app\"]` or `[\"execute\", \"frappe.ping\"]`)."
                    }
                }
            }
        }
    ])
}

fn handle_tool_call(id: Value, params: &Value, config: &McpServerConfig) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(id, -32602, "Missing tool `name`");
    };
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let execution = match name {
        "frappe_studio_list_benches" => tool_list_benches(&arguments, config),
        "frappe_studio_health" => tool_health(),
        "frappe_studio_get_site_apps" => tool_get_site_apps(&arguments),
        "frappe_studio_find_doctypes" => tool_find_doctypes(&arguments),
        "frappe_studio_doctype_info" => tool_doctype_info(&arguments),
        "frappe_studio_read_logs" => tool_read_logs(&arguments, config),
        "frappe_studio_create_bench" => tool_create_bench(&arguments, config),
        "frappe_studio_start_bench" => tool_start_bench(&arguments, config),
        "frappe_studio_stop_bench" => tool_stop_bench(&arguments, config),
        "frappe_studio_build_assets" => tool_build_assets(&arguments, config),
        "frappe_studio_reassign_ports" => tool_reassign_ports(&arguments, config),
        "frappe_studio_setup_debugger" => tool_setup_debugger(&arguments),
        "frappe_studio_create_site" => tool_create_site(&arguments, config),
        "frappe_studio_migrate_site" => tool_migrate_site(&arguments, config),
        "frappe_studio_clear_cache" => tool_clear_cache(&arguments, config),
        "frappe_studio_backup_site" => tool_backup_site(&arguments, config),
        "frappe_studio_restore_site" => tool_restore_site(&arguments, config),
        "frappe_studio_drop_site" => tool_drop_site(&arguments, config),
        "frappe_studio_set_site_config" => tool_set_site_config(&arguments, config),
        "frappe_studio_create_app" => tool_create_app(&arguments, config),
        "frappe_studio_get_app" => tool_get_app(&arguments, config),
        "frappe_studio_install_app" => tool_install_app(&arguments, config),
        "frappe_studio_uninstall_app" => tool_uninstall_app(&arguments, config),
        "frappe_studio_remove_app" => tool_remove_app(&arguments, config),
        "frappe_studio_run_frappe_command" => tool_run_frappe_command(&arguments, config),
        other => Err(anyhow::anyhow!("Unknown tool: {other}")),
    };

    match execution {
        Ok(value) => {
            let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
            jsonrpc_result(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                }),
            )
        }
        Err(error) => jsonrpc_result(
            id,
            json!({
                "content": [{ "type": "text", "text": format!("Error: {error}") }],
                "isError": true
            }),
        ),
    }
}

fn load_bench(arguments: &Value) -> Result<BenchInfo> {
    let bench_path = required_string(arguments, "bench_path")?;
    inspect_bench(Path::new(&bench_path), BenchSource::Manual)
        .with_context(|| format!("Not a valid Frappe bench: {bench_path}"))
}

fn tool_list_benches(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let scan_roots = read_path_array(arguments, "scan_roots")
        .unwrap_or_else(|| config.default_scan_roots.clone());
    let workspace_folders = read_path_array(arguments, "workspace_folders").unwrap_or_default();
    let manual_benches = read_path_array(arguments, "manual_benches")
        .unwrap_or_else(|| config.default_manual_benches.clone());

    let mut benches = discover_benches(&DiscoverBenchesOptions {
        workspace_folders,
        scan_roots,
        manual_benches,
        pilot_benches_dir: None,
        home_dir: None,
    });

    let registry = ProcessRegistry::new(config.data_dir.clone());
    registry.hydrate_benches(&mut benches, "mcp")?;

    let snapshot = benches.clone();
    for bench in &mut benches {
        let mut checker = default_is_port_free;
        bench.port_conflicts = detect_port_conflicts(bench, &snapshot, Some(&mut checker));
    }

    Ok(json!({
        "count": benches.len(),
        "benches": benches,
    }))
}

fn tool_health() -> Result<Value> {
    Ok(serde_json::to_value(check_health())?)
}

fn tool_get_site_apps(arguments: &Value) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let site_name = required_string(arguments, "site_name")?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());
    let result = list_site_apps(&bench, &site_name, node.node_bin_dir.as_deref())?;
    Ok(serde_json::to_value(result)?)
}

fn tool_read_logs(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let limit = arguments
        .get("lines")
        .and_then(Value::as_u64)
        .map(|v| v.clamp(1, 1000) as usize)
        .unwrap_or(100);

    let log_path = if let Some(filename) = optional_string(arguments, "log_file") {
        ensure!(
            !filename.contains('/') && !filename.contains('\\') && !filename.contains(".."),
            "log_file must be a plain filename inside the bench's logs/ directory."
        );
        bench.path.join("logs").join(filename)
    } else {
        bench_log_path(&config.data_dir, &bench.realpath)
    };

    let available_bench_logs: Vec<String> = fs::read_dir(bench.path.join("logs"))
        .ok()
        .map(|entries| {
            let mut names: Vec<String> = entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().is_file())
                .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
                .collect();
            names.sort();
            names
        })
        .unwrap_or_default();

    if !log_path.is_file() {
        return Ok(json!({
            "log_path": log_path,
            "exists": false,
            "lines": [],
            "available_bench_logs": available_bench_logs,
        }));
    }

    let raw = fs::read_to_string(&log_path)
        .with_context(|| format!("reading log file {}", log_path.display()))?;
    let all_lines: Vec<&str> = raw.lines().collect();
    let total_lines = all_lines.len();
    let start = total_lines.saturating_sub(limit);
    let tail: Vec<&str> = all_lines[start..].to_vec();

    Ok(json!({
        "log_path": log_path,
        "exists": true,
        "total_lines": total_lines,
        "returned_lines": tail.len(),
        "lines": tail,
        "available_bench_logs": available_bench_logs,
    }))
}

fn tool_create_bench(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let name = required_string(arguments, "name")?;
    let manager = match optional_string(arguments, "manager").as_deref() {
        Some("bench") => BenchManager::Bench,
        Some("pilot") | None => BenchManager::Pilot,
        Some(other) => bail!("Unsupported bench manager `{other}`. Expected 'pilot' or 'bench'."),
    };
    let branch = optional_string(arguments, "branch").unwrap_or_else(|| "version-16".to_string());
    let database = if manager == BenchManager::Pilot {
        Some(optional_string(arguments, "database").unwrap_or_else(|| "mariadb".to_string()))
    } else {
        None
    };
    let parent_dir = optional_string(arguments, "parent_dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join("frappe-benches"))
                .unwrap_or_else(|| PathBuf::from("frappe-benches"))
        });

    let existing = discover_benches(&DiscoverBenchesOptions {
        workspace_folders: Vec::new(),
        scan_roots: config.default_scan_roots.clone(),
        manual_benches: config.default_manual_benches.clone(),
        pilot_benches_dir: None,
        home_dir: None,
    });

    let input = CreateBenchInput {
        manager,
        name,
        parent_dir,
        branch,
        database,
        python_version: optional_string(arguments, "python_version"),
        node_version: optional_string(arguments, "node_version"),
        skip_assets: arguments
            .get("skip_assets")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };

    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);
    let created = create_bench(&input, &existing, &mut sink)?;

    Ok(json!({
        "bench": created,
        "output": buffer.to_json(),
    }))
}

fn find_live_record(
    registry: &ProcessRegistry,
    bench_realpath: &Path,
) -> Result<Option<RunningBenchRecord>> {
    let target = fs::canonicalize(bench_realpath).unwrap_or_else(|_| bench_realpath.to_path_buf());
    Ok(registry.load_live_records()?.into_iter().find(|record| {
        let candidate =
            fs::canonicalize(&record.bench_path).unwrap_or_else(|_| record.bench_path.clone());
        candidate == target
    }))
}

fn tool_start_bench(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let mode = match optional_string(arguments, "mode").as_deref() {
        Some("debug") => BenchRunMode::Debug,
        Some("normal") | None => BenchRunMode::Normal,
        Some(other) => bail!("Unsupported run mode `{other}`. Expected 'normal' or 'debug'."),
    };
    let node_override = optional_string(arguments, "node_version");
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let registry = ProcessRegistry::new(config.data_dir.clone());
    let log_file = bench_log_path(&config.data_dir, &bench.realpath);
    if let Some(existing) = find_live_record(&registry, &bench.realpath)? {
        return Ok(json!({
            "already_running": true,
            "bench": bench.name,
            "pgid": existing.pgid,
            "mode": format!("{:?}", existing.mode),
            "log_file": log_file,
        }));
    }

    let node = resolve_existing_bench_node(node_override.as_deref(), bench.node_path.as_deref());
    let pgid = spawn_bench_process(&bench, mode, node.node_bin_dir.as_deref(), &log_file)?;

    registry.register(RunningBenchRecord {
        bench_path: bench.realpath.clone(),
        pgid,
        mode,
        owner_window_id: "mcp".to_string(),
        started_at: chrono::Utc::now().to_rfc3339(),
    })?;

    Ok(json!({
        "started": true,
        "bench": bench.name,
        "manager": bench.manager.label(),
        "pgid": pgid,
        "mode": format!("{mode:?}"),
        "log_file": log_file,
        "ports": bench.ports,
        "admin_url": bench.admin_url,
    }))
}

fn tool_stop_bench(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let registry = ProcessRegistry::new(config.data_dir.clone());
    let pgid = find_live_record(&registry, &bench.realpath)?.map(|record| record.pgid);

    stop_bench_process(&bench, pgid, STOP_GRACE_TIMEOUT)?;
    registry.unregister(&bench.realpath)?;

    Ok(json!({
        "stopped": true,
        "bench": bench.name,
        "pgid": pgid,
    }))
}

fn tool_build_assets(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let node_override = optional_string(arguments, "node_version");
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(node_override.as_deref(), bench.node_path.as_deref());
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);

    if bench.manager == BenchManager::Pilot
        && bench.python_path.is_none()
        && bench.sites.is_empty()
    {
        init_pilot_bench(&bench, false, &mut sink)?;
    }
    build_bench_assets(&bench, node.node_bin_dir.as_deref(), &mut sink)?;

    Ok(json!({
        "bench": bench.name,
        "succeeded": true,
        "output": buffer.to_json(),
    }))
}

fn tool_reassign_ports(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    ensure!(
        bench.manager == BenchManager::Bench,
        "Pilot benches manage ports in `bench.toml` — edit `{}/bench.toml` directly.",
        bench.path.display()
    );
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let registry = ProcessRegistry::new(config.data_dir.clone());
    if find_live_record(&registry, &bench.realpath)?.is_some() {
        bail!("Stop bench `{}` before reassigning its ports.", bench.name);
    }

    let scan_roots = read_path_array(arguments, "scan_roots")
        .unwrap_or_else(|| config.default_scan_roots.clone());
    let all_benches = discover_benches(&DiscoverBenchesOptions {
        workspace_folders: Vec::new(),
        scan_roots,
        manual_benches: config.default_manual_benches.clone(),
        pilot_benches_dir: None,
        home_dir: None,
    });
    let other_benches: Vec<BenchInfo> = all_benches
        .into_iter()
        .filter(|other| other.realpath != bench.realpath)
        .collect();

    let block = allocate_free_port_block(&other_benches, default_is_port_free)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);

    apply_port_block_to_bench(&bench.path, block, true, |args| {
        let string_args: Vec<String> = args.iter().map(|v| (*v).to_string()).collect();
        run_bench_command(
            &bench.path,
            &string_args,
            node.node_bin_dir.as_deref(),
            &[],
            &mut sink,
        )?;
        Ok(())
    })?;

    Ok(json!({
        "bench": bench.name,
        "ports": block,
        "output": buffer.to_json(),
    }))
}

fn tool_create_site(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let site_name = required_string(arguments, "site_name")?;
    let admin_password =
        optional_string(arguments, "admin_password").unwrap_or_else(|| "admin".to_string());
    let install_apps = read_string_array(arguments, "install_apps").unwrap_or_default();
    let db_auth = resolve_mcp_db_auth(&bench, arguments)?;
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());

    let input = CreateSiteInput {
        site_name: site_name.clone(),
        admin_password,
        install_apps,
    };
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);
    create_site(&bench, &input, &db_auth, node.node_bin_dir.as_deref(), &mut sink)?;

    Ok(json!({
        "bench": bench.name,
        "site_name": site_name,
        "url": site_browser_url(&site_name, bench.ports),
        "hosts_warning": check_hosts_warning(&site_name, None),
        "output": buffer.to_json(),
    }))
}

fn tool_migrate_site(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let site_name = optional_string(arguments, "site_name").unwrap_or_else(|| "all".to_string());
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);

    if site_name == "all" {
        let args = vec!["--site".to_string(), "all".to_string(), "migrate".to_string()];
        run_frappe_cli_command(&bench, &args, node.node_bin_dir.as_deref(), &[], &mut sink)?;
    } else {
        migrate_site(&bench, &site_name, node.node_bin_dir.as_deref(), &mut sink)?;
    }

    Ok(json!({
        "bench": bench.name,
        "site_name": site_name,
        "succeeded": true,
        "output": buffer.to_json(),
    }))
}

fn tool_clear_cache(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let site_name = optional_string(arguments, "site_name").unwrap_or_else(|| "all".to_string());
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);

    if site_name == "all" {
        let args = vec![
            "--site".to_string(),
            "all".to_string(),
            "clear-cache".to_string(),
        ];
        run_frappe_cli_command(&bench, &args, node.node_bin_dir.as_deref(), &[], &mut sink)?;
    } else {
        clear_site_cache(&bench, &site_name, node.node_bin_dir.as_deref(), &mut sink)?;
    }

    Ok(json!({
        "bench": bench.name,
        "site_name": site_name,
        "succeeded": true,
        "output": buffer.to_json(),
    }))
}

fn tool_backup_site(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let site_name = required_string(arguments, "site_name")?;
    let with_files = arguments
        .get("with_files")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);

    backup_site(
        &bench,
        &BackupSiteInput {
            site_name: site_name.clone(),
            with_files,
        },
        node.node_bin_dir.as_deref(),
        &mut sink,
    )?;

    Ok(json!({
        "bench": bench.name,
        "site_name": site_name,
        "with_files": with_files,
        "succeeded": true,
        "output": buffer.to_json(),
    }))
}

fn tool_restore_site(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let site_name = required_string(arguments, "site_name")?;
    let db_backup_path = PathBuf::from(required_string(arguments, "db_backup_path")?);
    let public_files_path = optional_string(arguments, "public_files_path").map(PathBuf::from);
    let private_files_path = optional_string(arguments, "private_files_path").map(PathBuf::from);
    let db_auth = resolve_mcp_db_auth(&bench, arguments)?;
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);

    restore_site(
        &bench,
        &RestoreSiteInput {
            site_name: site_name.clone(),
            db_backup_path,
            public_files_path,
            private_files_path,
        },
        &db_auth,
        node.node_bin_dir.as_deref(),
        &mut sink,
    )?;

    Ok(json!({
        "bench": bench.name,
        "site_name": site_name,
        "succeeded": true,
        "output": buffer.to_json(),
    }))
}

fn tool_drop_site(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let site_name = required_string(arguments, "site_name")?;
    let confirm = required_string(arguments, "confirm_site_name")?;
    ensure!(
        confirm == site_name,
        "Confirmation failed: `confirm_site_name` (`{confirm}`) must exactly match `site_name` (`{site_name}`)."
    );
    let backup_before_drop = arguments
        .get("backup_before_drop")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let db_auth = resolve_mcp_db_auth(&bench, arguments)?;
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);

    drop_site(
        &bench,
        &DropSiteInput {
            site_name: site_name.clone(),
            backup_before_drop,
        },
        &db_auth,
        node.node_bin_dir.as_deref(),
        &mut sink,
    )?;

    Ok(json!({
        "bench": bench.name,
        "site_name": site_name,
        "dropped": true,
        "output": buffer.to_json(),
    }))
}

fn tool_set_site_config(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let site_name = required_string(arguments, "site_name")?;
    validate_site_name(&site_name)?;
    let key = required_string(arguments, "key")?;
    let value = required_string(arguments, "value")?;
    let parse = arguments
        .get("parse")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);

    let mut args = vec![
        "--site".to_string(),
        site_name.clone(),
        "set-config".to_string(),
        key.clone(),
        value.clone(),
    ];
    if parse {
        args.push("--as-dict".to_string());
    }
    // Try with `--as-dict` only for structured JSON/bool/int values; plain scalars work directly.
    if parse && !(value.starts_with('{') || value.starts_with('[')) {
        args.pop();
    }

    run_frappe_cli_command(&bench, &args, node.node_bin_dir.as_deref(), &[], &mut sink)?;

    Ok(json!({
        "bench": bench.name,
        "site_name": site_name,
        "key": key,
        "value": value,
        "succeeded": true,
        "output": buffer.to_json(),
    }))
}

fn tool_create_app(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let app_name = required_string(arguments, "app_name")?;
    let input = CreateAppInput {
        app_name: app_name.clone(),
        app_title: optional_string(arguments, "app_title").unwrap_or_default(),
        app_description: optional_string(arguments, "app_description").unwrap_or_default(),
        app_publisher: optional_string(arguments, "app_publisher").unwrap_or_default(),
        app_email: optional_string(arguments, "app_email").unwrap_or_default(),
        app_license: optional_string(arguments, "app_license")
            .unwrap_or_else(|| "MIT".to_string()),
        create_git_repo: arguments
            .get("create_git_repo")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        create_github_workflow: arguments
            .get("create_github_workflow")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        target_site: optional_string(arguments, "target_site"),
    };

    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);

    let app_dir = create_app(&bench, &input, node.node_bin_dir.as_deref(), &mut sink)?;

    Ok(json!({
        "bench": bench.name,
        "app_name": app_name,
        "app_path": app_dir,
        "output": buffer.to_json(),
    }))
}

fn tool_get_app(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let raw_source = required_string(arguments, "source")?;
    let source = APP_PRESETS
        .iter()
        .find(|preset| preset.name.eq_ignore_ascii_case(&raw_source))
        .map(|preset| preset.repo_url.to_string())
        .unwrap_or(raw_source);
    let branch = optional_string(arguments, "branch");

    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);

    get_app(
        &bench,
        &GetAppInput {
            source: source.clone(),
            branch: branch.clone(),
        },
        node.node_bin_dir.as_deref(),
        &mut sink,
    )?;

    Ok(json!({
        "bench": bench.name,
        "source": source,
        "branch": branch,
        "succeeded": true,
        "output": buffer.to_json(),
    }))
}

fn tool_install_app(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let site_name = required_string(arguments, "site_name")?;
    let app_name = required_string(arguments, "app_name")?;
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);

    install_app_on_site(
        &bench,
        &site_name,
        &app_name,
        node.node_bin_dir.as_deref(),
        &mut sink,
    )?;

    Ok(json!({
        "bench": bench.name,
        "site_name": site_name,
        "app_name": app_name,
        "installed": true,
        "output": buffer.to_json(),
    }))
}

fn tool_uninstall_app(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let site_name = required_string(arguments, "site_name")?;
    let app_name = required_string(arguments, "app_name")?;
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);

    uninstall_app_from_site(
        &bench,
        &site_name,
        &app_name,
        node.node_bin_dir.as_deref(),
        &mut sink,
    )?;

    Ok(json!({
        "bench": bench.name,
        "site_name": site_name,
        "app_name": app_name,
        "uninstalled": true,
        "output": buffer.to_json(),
    }))
}

fn tool_remove_app(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let app_name = required_string(arguments, "app_name")?;
    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());

    let mut installed_on_sites = Vec::new();
    for site in &bench.sites {
        match list_site_apps(&bench, &site.name, node.node_bin_dir.as_deref())? {
            SiteAppsResult::Ok { apps } => {
                if apps.iter().any(|installed| installed == &app_name) {
                    installed_on_sites.push(site.name.clone());
                }
            }
            SiteAppsResult::DbOffline { message } => {
                bail!(
                    "Cannot verify whether `{app_name}` is installed on `{}` because MariaDB is offline: {message}",
                    site.name
                );
            }
        }
    }

    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);
    remove_app(
        &bench,
        &app_name,
        &installed_on_sites,
        node.node_bin_dir.as_deref(),
        &mut sink,
    )?;

    Ok(json!({
        "bench": bench.name,
        "app_name": app_name,
        "removed": true,
        "output": buffer.to_json(),
    }))
}

fn tool_run_frappe_command(arguments: &Value, config: &McpServerConfig) -> Result<Value> {
    let bench = load_bench(arguments)?;
    let raw_args = read_string_array(arguments, "args").unwrap_or_default();
    ensure!(
        !raw_args.is_empty(),
        "Argument `args` must be a non-empty array of CLI arguments."
    );
    ensure!(
        !raw_args.iter().any(|arg| arg == "console" || arg == "mariadb"),
        "Interactive shells (`console`, `mariadb`) cannot run over MCP stdio. Use `execute` or `run-tests` instead."
    );

    let mut args = Vec::new();
    if let Some(site_name) = optional_string(arguments, "site_name") {
        if site_name != "all" {
            validate_site_name(&site_name)?;
        }
        if !raw_args.iter().any(|arg| arg == "--site") {
            args.push("--site".to_string());
            args.push(site_name);
        }
    }
    args.extend(raw_args);

    let _lock = BenchLock::acquire(&config.data_dir, &bench.realpath)?;
    let node = resolve_existing_bench_node(None, bench.node_path.as_deref());
    let mut buffer = OutputBuffer::new();
    let mut sink = |line: &str| buffer.push(line);

    let result = run_frappe_cli_command(&bench, &args, node.node_bin_dir.as_deref(), &[], &mut sink)?;

    Ok(json!({
        "bench": bench.name,
        "manager": bench.manager.label(),
        "args": args,
        "exit_code": result.exit_code,
        "output": buffer.to_json(),
    }))
}

fn resolve_mcp_db_auth(bench: &BenchInfo, arguments: &Value) -> Result<DbAuthCredentials> {
    let mode = match optional_string(arguments, "mariadb_auth_mode").as_deref() {
        Some("socket") => MariadbAuthMode::Socket,
        Some("password") | None => MariadbAuthMode::Password,
        Some(other) => bail!("Unsupported mariadb_auth_mode `{other}`. Expected 'password' or 'socket'."),
    };
    let explicit_user = optional_string(arguments, "mariadb_root_username");
    let explicit_pass = optional_string(arguments, "mariadb_root_password");

    if mode == MariadbAuthMode::Socket {
        return Ok(DbAuthCredentials {
            mode,
            root_password: None,
            root_username: explicit_user,
        });
    }

    if let Some(password) = explicit_pass {
        return Ok(DbAuthCredentials {
            mode,
            root_password: Some(password),
            root_username: explicit_user,
        });
    }

    if let Ok(env_pass) = std::env::var("FRAPPE_STUDIO_DB_ROOT_PASSWORD")
        && !env_pass.is_empty()
    {
        return Ok(DbAuthCredentials {
            mode,
            root_password: Some(env_pass),
            root_username: explicit_user.or_else(|| std::env::var("FRAPPE_STUDIO_DB_ROOT_USER").ok()),
        });
    }

    if let Some(oobe) = read_oobe_credentials(&default_oobe_credentials_path()) {
        return Ok(DbAuthCredentials {
            mode,
            root_password: Some(oobe.root_password),
            root_username: explicit_user.or(oobe.root_username),
        });
    }

    if let Some((stored_user, stored_pass)) = read_dev_credentials_file() {
        return Ok(DbAuthCredentials {
            mode,
            root_password: Some(stored_pass),
            root_username: explicit_user.or(Some(stored_user)),
        });
    }

    if bench.manager == BenchManager::Pilot {
        return Ok(DbAuthCredentials {
            mode,
            root_password: None,
            root_username: explicit_user,
        });
    }

    bail!(
        "No MariaDB root password available. Pass `mariadb_root_password`, set `FRAPPE_STUDIO_DB_ROOT_PASSWORD`, or save DB Credentials in Frappe Studio."
    )
}

fn read_dev_credentials_file() -> Option<(String, String)> {
    let mut candidates = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let base = PathBuf::from(xdg);
        candidates.push(base.join("zed/development_credentials"));
        candidates.push(base.join("benchpress/development_credentials"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        let base = PathBuf::from(home).join(".config");
        candidates.push(base.join("zed/development_credentials"));
        candidates.push(base.join("benchpress/development_credentials"));
    }

    for path in candidates {
        let Ok(raw) = fs::read(&path) else {
            continue;
        };
        let Ok(map) = serde_json::from_slice::<HashMap<String, (String, Vec<u8>)>>(&raw) else {
            continue;
        };
        if let Some((user, bytes)) = map.get(DB_CREDENTIALS_URL)
            && let Ok(password) = String::from_utf8(bytes.clone())
            && !password.is_empty()
        {
            return Some((user.clone(), password));
        }
    }
    None
}

#[derive(Clone, Debug)]
struct DiscoveredDocType {
    name: String,
    app: String,
    module: String,
    json_path: PathBuf,
}

fn collect_bench_doctypes(bench_path: &Path, app_filter: Option<&str>) -> Vec<DiscoveredDocType> {
    let apps_dir = bench_path.join("apps");
    let Ok(app_entries) = fs::read_dir(&apps_dir) else {
        return Vec::new();
    };

    let mut results = Vec::new();
    for app_entry in app_entries.filter_map(Result::ok) {
        let app_root = app_entry.path();
        if !app_root.is_dir() {
            continue;
        }
        let Some(app_name) = app_entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if let Some(filter) = app_filter {
            if !app_name.eq_ignore_ascii_case(filter) {
                continue;
            }
        }

        let package_dir = app_root.join(&app_name);
        let Ok(module_entries) = fs::read_dir(&package_dir) else {
            continue;
        };
        for module_entry in module_entries.filter_map(Result::ok) {
            let module_dir = module_entry.path();
            if !module_dir.is_dir() {
                continue;
            }
            let Some(module_name) = module_entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let doctype_root = module_dir.join("doctype");
            let Ok(dt_entries) = fs::read_dir(&doctype_root) else {
                continue;
            };
            for dt_entry in dt_entries.filter_map(Result::ok) {
                let dt_dir = dt_entry.path();
                if !dt_dir.is_dir() {
                    continue;
                }
                let Some(dt_slug) = dt_entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                let json_path = dt_dir.join(format!("{dt_slug}.json"));
                if !json_path.is_file() {
                    continue;
                }
                let display_name = fs::read_to_string(&json_path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .and_then(|val| val.get("name").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or(dt_slug);
                results.push(DiscoveredDocType {
                    name: display_name,
                    app: app_name.clone(),
                    module: module_name.clone(),
                    json_path,
                });
            }
        }
    }

    results.sort_by(|left, right| {
        left.app
            .cmp(&right.app)
            .then_with(|| left.name.cmp(&right.name))
    });
    results
}

fn tool_find_doctypes(arguments: &Value) -> Result<Value> {
    let bench_path = PathBuf::from(required_string(arguments, "bench_path")?);
    let app_filter = arguments
        .get("app_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let query = arguments
        .get("query")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    let limit = arguments
        .get("limit")
        .and_then(Value::as_u64)
        .map(|value| value.min(500) as usize)
        .unwrap_or(50);

    let all = collect_bench_doctypes(&bench_path, app_filter);
    let filtered: Vec<Value> = all
        .into_iter()
        .filter(|item| match &query {
            Some(q) => {
                item.name.to_ascii_lowercase().contains(q)
                    || item.module.to_ascii_lowercase().contains(q)
            }
            None => true,
        })
        .take(limit)
        .map(|item| {
            json!({
                "name": item.name,
                "app": item.app,
                "module": item.module,
                "json_path": item.json_path,
            })
        })
        .collect();

    Ok(json!({
        "count": filtered.len(),
        "doctypes": filtered,
    }))
}

fn tool_doctype_info(arguments: &Value) -> Result<Value> {
    let bench_path = PathBuf::from(required_string(arguments, "bench_path")?);
    let doctype = required_string(arguments, "doctype")?;
    let app_filter = arguments
        .get("app_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let normalized_query = normalize_doctype_key(&doctype);
    let all = collect_bench_doctypes(&bench_path, app_filter);
    let matched = all
        .into_iter()
        .find(|item| normalize_doctype_key(&item.name) == normalized_query)
        .with_context(|| format!("DocType `{doctype}` not found in {}", bench_path.display()))?;

    let raw = fs::read_to_string(&matched.json_path)?;
    let schema: Value = serde_json::from_str(&raw)?;
    let fields: Vec<Value> = schema
        .get("fields")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .map(|field| {
                    json!({
                        "fieldname": field.get("fieldname").cloned().unwrap_or(Value::Null),
                        "fieldtype": field.get("fieldtype").cloned().unwrap_or(Value::Null),
                        "label": field.get("label").cloned().unwrap_or(Value::Null),
                        "options": field.get("options").cloned().unwrap_or(Value::Null),
                        "reqd": field.get("reqd").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let stem = matched
        .json_path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let parent_dir = matched.json_path.parent().unwrap_or(Path::new(""));
    let py_controller = parent_dir.join(format!("{stem}.py"));
    let js_controller = parent_dir.join(format!("{stem}.js"));

    Ok(json!({
        "name": matched.name,
        "app": matched.app,
        "module": schema.get("module").cloned().unwrap_or_else(|| json!(matched.module)),
        "istable": schema.get("istable").cloned().unwrap_or(json!(0)),
        "issingle": schema.get("issingle").cloned().unwrap_or(json!(0)),
        "is_submittable": schema.get("is_submittable").cloned().unwrap_or(json!(0)),
        "json_path": matched.json_path,
        "py_controller": py_controller.is_file().then_some(py_controller),
        "js_controller": js_controller.is_file().then_some(js_controller),
        "field_count": fields.len(),
        "fields": fields,
        "permissions": schema.get("permissions").cloned().unwrap_or(json!([])),
    }))
}

fn tool_setup_debugger(arguments: &Value) -> Result<Value> {
    let bench_path = PathBuf::from(required_string(arguments, "bench_path")?);
    let target_dir = optional_string(arguments, "target_dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| bench_path.clone());

    let bench = inspect_bench(&bench_path, BenchSource::Manual)
        .with_context(|| format!("Not a valid Frappe bench: {}", bench_path.display()))?;
    let generated = generate_zed_debug_config(&bench, &target_dir)?;

    Ok(json!({
        "config_path": generated.config_path,
        "label": generated.label,
        "webserver_port": generated.webserver_port,
    }))
}

fn normalize_doctype_key(name: &str) -> String {
    name.trim()
        .to_ascii_lowercase()
        .replace([' ', '-'], "_")
}

fn required_string(arguments: &Value, key: &str) -> Result<String> {
    let Some(value) = optional_string(arguments, key) else {
        bail!("Missing required string argument `{key}`.");
    };
    Ok(value)
}

fn optional_string(arguments: &Value, key: &str) -> Option<String> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn read_string_array(arguments: &Value, key: &str) -> Option<Vec<String>> {
    let items = arguments.get(key)?.as_array()?;
    Some(
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
    )
}

fn read_path_array(arguments: &Value, key: &str) -> Option<Vec<PathBuf>> {
    let items = arguments.get(key)?.as_array()?;
    Some(
        items
            .iter()
            .filter_map(Value::as_str)
            .map(PathBuf::from)
            .collect(),
    )
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_initialize_tools_list_and_doctype_queries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let bench = temp.path().join("demo-bench");
        let doctype_dir = bench.join("apps/my_app/my_app/billing/doctype/invoice_item");
        fs::create_dir_all(&doctype_dir)?;
        fs::create_dir_all(bench.join("sites"))?;
        fs::create_dir_all(bench.join("env/bin"))?;
        fs::write(bench.join("env/bin/python"), "")?;
        fs::write(
            doctype_dir.join("invoice_item.json"),
            r#"{
                "name": "Invoice Item",
                "module": "Billing",
                "istable": 1,
                "fields": [
                    {"fieldname": "item_code", "fieldtype": "Link", "label": "Item Code", "options": "Item", "reqd": 1}
                ]
            }"#,
        )?;
        fs::write(doctype_dir.join("invoice_item.py"), "class InvoiceItem: pass\n")?;

        let config = McpServerConfig {
            default_scan_roots: vec![temp.path().to_path_buf()],
            default_manual_benches: Vec::new(),
            data_dir: temp.path().join("data"),
        };

        let init = handle_jsonrpc_message(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            &config,
        )
        .context("initialize must return response")?;
        assert_eq!(init["result"]["serverInfo"]["name"], "frappe-studio-mcp");

        let tools = handle_jsonrpc_message(
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            &config,
        )
        .context("tools/list must return response")?;
        let tool_list = tools["result"]["tools"]
            .as_array()
            .context("tools array")?;
        assert_eq!(tool_list.len(), 25);

        let found = handle_jsonrpc_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "frappe_studio_find_doctypes",
                    "arguments": {
                        "bench_path": bench,
                        "query": "invoice"
                    }
                }
            }),
            &config,
        )
        .context("find_doctypes response")?;
        assert_eq!(found["result"]["isError"], false);
        let found_text = found["result"]["content"][0]["text"]
            .as_str()
            .context("text content")?;
        assert!(found_text.contains("Invoice Item"));

        let info = handle_jsonrpc_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "frappe_studio_doctype_info",
                    "arguments": {
                        "bench_path": bench,
                        "doctype": "Invoice Item"
                    }
                }
            }),
            &config,
        )
        .context("doctype_info response")?;
        let info_text = info["result"]["content"][0]["text"]
            .as_str()
            .context("info text")?;
        assert!(info_text.contains("item_code"));
        assert!(info_text.contains("invoice_item.py"));

        let debug = handle_jsonrpc_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "frappe_studio_setup_debugger",
                    "arguments": {
                        "bench_path": bench
                    }
                }
            }),
            &config,
        )
        .context("setup_debugger response")?;
        assert_eq!(debug["result"]["isError"], false);
        assert!(bench.join(".zed/debug.json").is_file());
        Ok(())
    }

    #[test]
    fn reads_bench_logs_and_enforces_safety_guards() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let bench = temp.path().join("demo-bench");
        fs::create_dir_all(bench.join("apps/frappe"))?;
        fs::create_dir_all(bench.join("sites"))?;
        fs::create_dir_all(bench.join("logs"))?;
        fs::create_dir_all(bench.join("env/bin"))?;
        fs::write(bench.join("env/bin/python"), "")?;
        fs::write(bench.join("logs/web.log"), "line1\nline2\nline3\n")?;

        let config = McpServerConfig {
            default_scan_roots: vec![temp.path().to_path_buf()],
            default_manual_benches: Vec::new(),
            data_dir: temp.path().join("data"),
        };

        let logs = handle_jsonrpc_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "frappe_studio_read_logs",
                    "arguments": {
                        "bench_path": bench,
                        "log_file": "web.log",
                        "lines": 2
                    }
                }
            }),
            &config,
        )
        .context("read_logs response")?;
        assert_eq!(logs["result"]["isError"], false);
        let logs_text = logs["result"]["content"][0]["text"]
            .as_str()
            .context("logs text")?;
        assert!(logs_text.contains("line2"));
        assert!(logs_text.contains("line3"));
        assert!(!logs_text.contains("line1"));

        let bad_drop = handle_jsonrpc_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "frappe_studio_drop_site",
                    "arguments": {
                        "bench_path": bench,
                        "site_name": "demo.localhost",
                        "confirm_site_name": "wrong.localhost"
                    }
                }
            }),
            &config,
        )
        .context("drop_site response")?;
        assert_eq!(bad_drop["result"]["isError"], true);

        let bad_shell = handle_jsonrpc_message(
            &json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": {
                    "name": "frappe_studio_run_frappe_command",
                    "arguments": {
                        "bench_path": bench,
                        "args": ["console"]
                    }
                }
            }),
            &config,
        )
        .context("run_frappe_command response")?;
        assert_eq!(bad_shell["result"]["isError"], true);
        Ok(())
    }
}
